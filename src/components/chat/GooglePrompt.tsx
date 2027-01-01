import { useState, type ReactNode } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import type { GoogleCard } from '@/lib/google';
import type { PendingApproval } from '@/lib/types';
import { useApprovalStore } from '@/stores/approvalStore';

/** A link in Google's message, as text with the address it leads to. It holds
    what the model wrote, so nothing in it can be followed. */
function DeadLink({ href, children }: { href?: string; children?: ReactNode }) {
  // An address written out, which the Markdown made a link of.
  if (href && [href, href.replace(/^mailto:/, '')].includes(String(children))) {
    return <span>{children}</span>;
  }
  return (
    <span>
      {children} <span className="muted google-card-address">({href || 'no address'})</span>
    </span>
  );
}

/** Nor is a picture fetched: that alone would tell its sender something. */
const NoPicture = ({ src, alt }: { src?: string; alt?: string }) => (
  <span className="muted google-card-address">
    [picture{alt ? ` “${alt}”` : ''}: {src || 'no address'}]
  </span>
);

const PLAIN = { a: DeadLink, img: NoPicture };
const PLUGINS = [remarkGfm];

/** A model wants to change something in the user's Google account. Either
    Kitty asks, with what will change, or Google does, in its own words and
    with its own two answers. Nothing happens until the user presses one;
    "Change…" sends their words back instead, and nothing is done either. */
export function GooglePrompt({
  approval,
  card,
  inline = true,
}: {
  approval: PendingApproval;
  card: GoogleCard;
  inline?: boolean;
}) {
  const answer = useApprovalStore((s) => s.answer);
  const clearError = useApprovalStore((s) => s.clearError);
  const busy = useApprovalStore((s) => s.answering.includes(approval.action_id));
  const [changing, setChanging] = useState(false);
  const [notes, setNotes] = useState('');
  const google = card.by === 'google';
  // As on every approval: Enter never answers, a focused button does on Space.
  const noEnter = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter') e.preventDefault();
  };
  const revise = () => {
    if (!busy && notes.trim() !== '') void answer(approval.action_id, 'revise', notes.trim());
  };
  const pick = (decision: 'allow' | 'always_allow' | 'reject') =>
    void answer(approval.action_id, decision);
  return (
    <div
      className={inline ? 'approval google-card' : 'approval google-card approval-in-dialog'}
      role={inline ? 'alertdialog' : undefined}
      aria-label={inline ? 'Approval for a change in Google' : undefined}
    >
      <div className="approval-head">
        <strong>
          {google
            ? `Google asks: ${card.question || `may Kitty ${card.title}?`}`
            : `Let the model ${card.title}?`}
        </strong>
      </div>
      <p className="muted approval-note">
        {card.place}
        {card.model && ` · asked by ${card.model}`}
      </p>
      {google ? (
        <div className="markdown google-card-body">
          <ReactMarkdown remarkPlugins={PLUGINS} components={PLAIN}>
            {card.message ?? ''}
          </ReactMarkdown>
        </div>
      ) : (
        <dl className="google-card-body">
          {(card.lines ?? []).map(([label, text], i) => (
            <div key={i} className="google-card-line">
              <dt className="muted">{label}</dt>
              <dd>{text}</dd>
            </div>
          ))}
        </dl>
      )}
      {approval.scheduled && (
        <p className="muted approval-note">
          This is a scheduled task. If nobody answers within 10 minutes, this is not done and the
          task carries on without it.
        </p>
      )}
      {changing ? (
        <>
          <label className="proposal-notes">
            <span className="muted">What should change?</span>
            <textarea
              value={notes}
              rows={3}
              autoFocus
              onChange={(e) => setNotes(e.target.value)}
              onKeyDown={(e) => {
                // This allows nothing: it only sends the words back.
                if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
                  e.preventDefault();
                  revise();
                }
              }}
              placeholder="Say what to do differently. Nothing is done now."
            />
          </label>
          <div className="actions">
            <button
              className="primary"
              disabled={busy || notes.trim() === ''}
              onKeyDown={noEnter}
              onClick={revise}
            >
              Ask for the change
            </button>
            <button
              disabled={busy}
              onKeyDown={noEnter}
              onClick={() => {
                clearError(approval.action_id);
                setChanging(false);
              }}
            >
              Back
            </button>
          </div>
        </>
      ) : (
        <div className="actions">
          <button
            className={card.danger ? 'danger' : 'primary'}
            disabled={busy}
            onKeyDown={noEnter}
            onClick={() => pick('allow')}
          >
            {(google && card.allow) || 'Allow once'}
          </button>
          {approval.can_always_allow !== false && (
            <button
              disabled={busy}
              onKeyDown={noEnter}
              onClick={() => pick('always_allow')}
              title="Stop asking for changes only you can see. You can revoke it in Settings → Tool permissions."
            >
              Always allow {approval.always_scope.label}
            </button>
          )}
          <button disabled={busy} onKeyDown={noEnter} onClick={() => setChanging(true)}>
            Change…
          </button>
          <button disabled={busy} onKeyDown={noEnter} onClick={() => pick('reject')}>
            {(google && card.deny) || 'Don’t allow'}
          </button>
        </div>
      )}
    </div>
  );
}
