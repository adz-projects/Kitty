import { useEffect, useRef, useState } from 'react';
import type { PendingApproval } from '@/lib/types';
import { ipc, onSshOutput } from '@/lib/ipc';
import {
  appendOutput,
  diffLabel,
  diffMark,
  needsPassword,
  type FileDiff,
  type SshOutcome,
  type SshPlanView,
  type SshScriptView,
} from '@/lib/ssh';
import { useApprovalStore } from '@/stores/approvalStore';
import { MarkdownBlocks } from './MarkdownBlocks';

// `/ssh`'s three cards (`bigtiny::ssh`). Nothing here reaches the server
// itself: Run asks Rust to run the call and answer it.

/** Approving must be deliberate: Enter never presses these buttons; a
    focused button still activates on Space (Phase 8 a11y). */
const noEnter = (e: React.KeyboardEvent) => {
  if (e.key === 'Enter') e.preventDefault();
};

function cardClass(inline: boolean, extra: string): string {
  return inline ? `approval ${extra}` : `approval ${extra} approval-in-dialog`;
}

/** Revise / Back controls shared by the plan and script cards. */
function ReviseBox({
  busy,
  placeholder,
  onSend,
  onBack,
}: {
  busy: boolean;
  placeholder: string;
  onSend: (notes: string) => void;
  onBack: () => void;
}) {
  const [notes, setNotes] = useState('');
  return (
    <>
      <label className="research-plan-notes">
        <span className="muted">What should change?</span>
        <textarea
          value={notes}
          rows={3}
          autoFocus
          onChange={(e) => setNotes(e.target.value)}
          placeholder={placeholder}
        />
      </label>
      <div className="actions">
        <button
          className="primary"
          disabled={busy || notes.trim() === ''}
          onKeyDown={noEnter}
          onClick={() => onSend(notes.trim())}
        >
          Send revisions
        </button>
        <button disabled={busy} onKeyDown={noEnter} onClick={onBack}>
          Back
        </button>
      </div>
    </>
  );
}

function List({ items }: { items: string[] }) {
  return (
    <ul className="ssh-list">
      {items.map((s, i) => (
        <li key={i}>{s}</li>
      ))}
    </ul>
  );
}

/** A plan for changing the server: approve, revise or reject. */
export function SshPlanPrompt({
  approval,
  inline = true,
}: {
  approval: PendingApproval;
  inline?: boolean;
}) {
  const answer = useApprovalStore((s) => s.answer);
  const busy = useApprovalStore((s) => s.answering.includes(approval.action_id));
  const [plan, setPlan] = useState<SshPlanView | null>(null);
  const [revising, setRevising] = useState(false);

  useEffect(() => {
    let live = true;
    ipc
      .previewSshPlan(approval.tool_args)
      .then((p) => live && setPlan(p))
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [approval.tool_args]);

  return (
    <div
      className={cardClass(inline, 'ssh-card')}
      role={inline ? 'alertdialog' : undefined}
      aria-label={inline ? 'Server plan to approve' : undefined}
    >
      <div className="approval-head">
        <strong>Server plan{plan?.goal ? `: ${plan.goal}` : ''}</strong>
        {plan?.needs_root && <span className="ssh-root-badge">Needs root</span>}
      </div>
      {!plan ? (
        <p className="muted">Reading the plan…</p>
      ) : (
        <div className="ssh-plan">
          {plan.findings && (
            <details>
              <summary>What it found</summary>
              <div className="research-plan-body">
                <MarkdownBlocks text={plan.findings} />
              </div>
            </details>
          )}
          {plan.steps.length > 0 && (
            <>
              <h4>Steps</h4>
              <ol className="ssh-list">
                {plan.steps.map((s, i) => (
                  <li key={i}>{s}</li>
                ))}
              </ol>
            </>
          )}
          {plan.changes.length > 0 && (
            <>
              <h4>Touches</h4>
              <List items={plan.changes} />
            </>
          )}
          {plan.verify && (
            <>
              <h4>How it checks</h4>
              <p>{plan.verify}</p>
            </>
          )}
          {plan.rollback && (
            <>
              <h4>How to undo it</h4>
              <p>{plan.rollback}</p>
            </>
          )}
          <p className="muted approval-note">
            Approving the plan runs nothing yet: you see and approve each script before it runs.
          </p>
        </div>
      )}
      {revising ? (
        <ReviseBox
          busy={busy}
          placeholder="e.g. use Caddy instead of nginx, and keep port 80 open"
          onSend={(notes) => void answer(approval.action_id, 'revise', notes)}
          onBack={() => setRevising(false)}
        />
      ) : (
        <div className="actions">
          <button
            className="primary"
            disabled={busy || !plan}
            onKeyDown={noEnter}
            onClick={() => void answer(approval.action_id, 'allow')}
          >
            Approve plan
          </button>
          <button disabled={busy} onKeyDown={noEnter} onClick={() => setRevising(true)}>
            Revise…
          </button>
          <button
            disabled={busy}
            onKeyDown={noEnter}
            onClick={() => void answer(approval.action_id, 'reject', 'The user rejected the plan.')}
          >
            Reject
          </button>
        </div>
      )}
    </div>
  );
}

/** A script waiting to run on the server: what it does, the script and its
    files, whether it runs as root, the sudo password when the host asks for
    one, and while it runs, its output with Stop. */
export function SshScriptPrompt({
  approval,
  inline = true,
}: {
  approval: PendingApproval;
  inline?: boolean;
}) {
  const answer = useApprovalStore((s) => s.answer);
  const answering = useApprovalStore((s) => s.answering.includes(approval.action_id));
  const [view, setView] = useState<SshScriptView | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [password, setPassword] = useState('');
  const [revising, setRevising] = useState(false);
  const [running, setRunning] = useState(false);
  const [lines, setLines] = useState<string[]>([]);
  const [result, setResult] = useState<SshOutcome | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [diffs, setDiffs] = useState<FileDiff[] | null>(null);
  const [diffError, setDiffError] = useState<string | null>(null);
  const outputRef = useRef<HTMLPreElement>(null);

  useEffect(() => {
    let live = true;
    ipc
      .previewSshScript(approval.session_id, approval.tool_args)
      .then((v) => {
        if (!live) return;
        setView(v);
        // Compare the files with the server's copies (one read-only
        // connection). The card works without it.
        if (v.files.length > 0 && v.problems.length === 0) {
          ipc
            .sshScriptDiffs(approval.session_id, approval.action_id)
            .then((d) => live && setDiffs(d))
            .catch((e) => live && setDiffError(String(e)));
        }
      })
      .catch(() => live && setLoadFailed(true));
    return () => {
      live = false;
    };
  }, [approval.session_id, approval.action_id, approval.tool_args]);

  useEffect(() => {
    const un = onSshOutput((e) => {
      if (e.action_id === approval.action_id) setLines((l) => appendOutput(l, e.line));
    });
    return () => {
      void un.then((f) => f());
    };
  }, [approval.action_id]);

  useEffect(() => {
    const el = outputRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [lines]);

  const busy = answering || running;
  const askPassword = view !== null && needsPassword(view);
  const blocked = !view || view.problems.length > 0 || (askPassword && password === '');

  const run = async () => {
    setRunning(true);
    setError(null);
    setLines([]);
    try {
      const outcome = await ipc.sshScriptApply(
        approval.session_id,
        approval.action_id,
        askPassword ? password : null
      );
      setResult(outcome);
    } catch (e) {
      setError(String(e));
    } finally {
      setPassword('');
      setRunning(false);
    }
  };

  return (
    <div
      className={cardClass(inline, 'ssh-card')}
      role={inline ? 'alertdialog' : undefined}
      aria-label={inline ? 'Server script to approve' : undefined}
    >
      <div className="approval-head">
        <strong>
          Run on <span className="ssh-host">{view?.host ?? '…'}</span>
          {view?.purpose ? `: ${view.purpose}` : ''}
        </strong>
        {view?.as_root && <span className="ssh-root-badge">Runs as root</span>}
      </div>
      {loadFailed ? (
        <p className="muted">The script could not be read.</p>
      ) : !view ? (
        <p className="muted">Reading the script…</p>
      ) : (
        <>
          <details open={!running && !result}>
            <summary>run.sh</summary>
            <pre className="approval-cmd ssh-script">{view.script}</pre>
          </details>
          {diffs && diffs.length > 0 && (
            <div className="ssh-diffs">
              <span className="muted">What its files change on the server</span>
              {diffs.map((d) => (
                <details key={`${d.name}:${d.path ?? ''}`} open={d.status === 'changed'}>
                  <summary>
                    <code>{d.path ?? d.name}</code>
                    <span className={`ssh-diff-badge ssh-diff-${d.status}`}>{diffLabel(d)}</span>
                  </summary>
                  {d.lines.length > 0 && (
                    <pre className="ssh-diff">
                      {d.lines.map((l, i) => (
                        <span key={i} className={`ssh-diff-line ssh-diff-${l.kind}`}>
                          {diffMark(l.kind)}
                          {l.text}
                        </span>
                      ))}
                    </pre>
                  )}
                </details>
              ))}
            </div>
          )}
          {view.files.length > 0 && !diffs && !diffError && (
            <p className="muted approval-note">Comparing its files with the server…</p>
          )}
          {diffError && (
            <p className="muted approval-note">
              Kitty could not compare its files with the server: {diffError}
            </p>
          )}
          {view.files.map((f) => (
            <details key={f.name}>
              <summary>{f.name}</summary>
              <pre className="approval-cmd ssh-script">{f.content}</pre>
            </details>
          ))}
          {view.problems.length > 0 && (
            <ul className="schedule-problems" role="status">
              {view.problems.map((p) => (
                <li key={p}>{p}</li>
              ))}
            </ul>
          )}
          {view.notes.map((n) => (
            <p key={n} className="muted approval-note">
              {n}
            </p>
          ))}
        </>
      )}
      {(running || lines.length > 0) && (
        <pre className="ssh-output" ref={outputRef} aria-live="polite">
          {lines.join('\n')}
        </pre>
      )}
      {result && (
        <p className={result.ok ? 'muted' : 'chat-error'}>
          {result.ok
            ? `Finished in ${result.seconds}s.`
            : (result.error ?? `It failed (exit code ${result.exit_code ?? '?'}).`)}
        </p>
      )}
      {error && <div className="chat-error">{error}</div>}
      {running ? (
        <div className="actions">
          <button
            onKeyDown={noEnter}
            onClick={() => void ipc.sshScriptStop(approval.action_id)}
            title="Ends the script on the server (and anything it started), then the connection."
          >
            Stop
          </button>
        </div>
      ) : result ? null : revising ? (
        <ReviseBox
          busy={busy}
          placeholder="e.g. back up the whole /etc/nginx folder first"
          onSend={(notes) => void answer(approval.action_id, 'revise', notes)}
          onBack={() => setRevising(false)}
        />
      ) : (
        <>
          {askPassword && (
            <label className="ssh-password">
              <span className="muted">Sudo password for {view?.host}</span>
              <input
                type="password"
                autoComplete="off"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                onKeyDown={noEnter}
              />
            </label>
          )}
          <div className="actions">
            <button
              className="primary"
              disabled={busy || blocked}
              onKeyDown={noEnter}
              onClick={() => void run()}
            >
              {view?.as_root ? 'Run as root' : 'Run'}
            </button>
            <button disabled={busy} onKeyDown={noEnter} onClick={() => setRevising(true)}>
              Revise…
            </button>
            <button
              disabled={busy}
              onKeyDown={noEnter}
              onClick={() =>
                void answer(approval.action_id, 'reject', 'The user did not run this script.')
              }
            >
              Don&apos;t run
            </button>
          </div>
        </>
      )}
    </div>
  );
}

/** A look-around command Kitty would not run on its own (it may change
    something): run it once, or deny it. */
export function SshCommandPrompt({
  approval,
  inline = true,
}: {
  approval: PendingApproval;
  inline?: boolean;
}) {
  const answer = useApprovalStore((s) => s.answer);
  const answering = useApprovalStore((s) => s.answering.includes(approval.action_id));
  const [running, setRunning] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const args = approval.tool_args as { command?: unknown } | null;
  const command = typeof args?.command === 'string' ? args.command : '';
  const busy = answering || running;

  const run = async () => {
    setRunning(true);
    setError(null);
    try {
      await ipc.sshInspectApply(approval.session_id, approval.action_id);
    } catch (e) {
      setError(String(e));
    } finally {
      setRunning(false);
    }
  };

  return (
    <div
      className={cardClass(inline, 'ssh-card')}
      role={inline ? 'alertdialog' : undefined}
      aria-label={inline ? 'Server command to approve' : undefined}
    >
      <div className="approval-head">
        <strong>Run this on the server?</strong>
      </div>
      <pre className="approval-cmd">{command}</pre>
      {approval.warning && <p className="muted approval-note">{approval.warning}</p>}
      {error && <div className="chat-error">{error}</div>}
      <div className="actions">
        <button
          className="primary"
          disabled={busy || !command}
          onKeyDown={noEnter}
          onClick={() => void run()}
        >
          {running ? 'Running…' : 'Run once'}
        </button>
        <button
          disabled={busy}
          onKeyDown={noEnter}
          onClick={() =>
            void answer(
              approval.action_id,
              'reject',
              'The user did not run this command. Look around with read-only commands, or put the change in a script.'
            )
          }
        >
          Deny
        </button>
      </div>
    </div>
  );
}
