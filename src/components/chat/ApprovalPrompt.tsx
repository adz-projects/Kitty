import type { PendingApproval } from '@/lib/types';
import { useApprovalStore } from '@/stores/approvalStore';
import { SCHEDULE_CHANGE_TOOL, SCHEDULE_TOOL } from '@/lib/schedule';
import { ScheduleChangePrompt, SchedulePrompt } from './SchedulePrompt';
import { SSH_INSPECT_TOOL, SSH_PLAN_TOOL, SSH_RUN_TOOL } from '@/lib/ssh';
import { SshCommandPrompt, SshPlanPrompt, SshScriptPrompt } from './SshPrompts';
import { TIDY_TOOL } from '@/lib/tidy';
import { TidyPrompt } from './TidyPrompt';
import { GooglePrompt } from './GooglePrompt';

/** A human-readable preview of the tool call's arguments: the command for a
    shell call, otherwise the arguments as JSON. */
export function previewArgs(input: unknown): string {
  if (input == null) return '';
  if (typeof input === 'string') return input;
  if (typeof input === 'object') {
    const obj = input as Record<string, unknown>;
    if (typeof obj.command === 'string') return obj.command;
    try {
      return JSON.stringify(obj, null, 2);
    } catch {
      return String(input);
    }
  }
  return String(input);
}

/** One approval: the tool, its exact arguments, why it was not answered
    automatically, and what "Always allow" would cover. Nothing runs until
    the user acts (CLAUDE.md Phase 3). Used inline in the chat that asked and
    in the interrupting dialog for any other chat. */
export function ApprovalPrompt({
  approval,
  inline = true,
}: {
  approval: PendingApproval;
  /** Inline in its chat (card chrome) rather than inside a dialog. */
  inline?: boolean;
}) {
  // The dialog shows it for itself.
  const error = useApprovalStore((s) =>
    inline && s.errorFor === approval.action_id ? s.error : null
  );
  return (
    <>
      <PromptFor approval={approval} inline={inline} />
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
    </>
  );
}

function PromptFor({ approval, inline }: { approval: PendingApproval; inline: boolean }) {
  if (approval.tool_name === SCHEDULE_TOOL) {
    return <SchedulePrompt approval={approval} inline={inline} />;
  }
  if (approval.tool_name === SCHEDULE_CHANGE_TOOL) {
    return <ScheduleChangePrompt approval={approval} inline={inline} />;
  }
  if (approval.tool_name === SSH_PLAN_TOOL) {
    return <SshPlanPrompt approval={approval} inline={inline} />;
  }
  if (approval.tool_name === SSH_RUN_TOOL) {
    return <SshScriptPrompt approval={approval} inline={inline} />;
  }
  if (approval.tool_name === SSH_INSPECT_TOOL) {
    return <SshCommandPrompt approval={approval} inline={inline} />;
  }
  if (approval.tool_name === TIDY_TOOL) {
    return <TidyPrompt approval={approval} inline={inline} />;
  }
  if (approval.card) {
    return <GooglePrompt approval={approval} card={approval.card} inline={inline} />;
  }
  return <ToolApprovalPrompt approval={approval} inline={inline} />;
}

function ToolApprovalPrompt({ approval, inline }: { approval: PendingApproval; inline: boolean }) {
  const answer = useApprovalStore((s) => s.answer);
  const busy = useApprovalStore((s) => s.answering.includes(approval.action_id));
  const preview = previewArgs(approval.tool_args);
  // A look at Google (a change has its own card): the engine's reason names the
  // services and accounts, which the tool's name does not.
  // Any other warning is a sentence of its own.
  const google =
    approval.tool_name.startsWith('google_') && !!approval.warning?.startsWith('wants to ');

  // Approving must be deliberate: Enter never approves; a focused button
  // still activates on Space (Phase 8 a11y).
  const noEnter = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter') e.preventDefault();
  };
  const pick = (decision: 'allow' | 'always_allow' | 'reject') =>
    void answer(approval.action_id, decision);

  return (
    <div
      className={inline ? 'approval' : 'approval approval-in-dialog'}
      role={inline ? 'alertdialog' : undefined}
      aria-label={inline ? 'Tool approval required' : undefined}
    >
      <div className="approval-head">
        <strong>
          {google ? `The model ${approval.warning}` : `Approve tool: ${approval.tool_name}?`}
        </strong>
      </div>
      {preview && <pre className="approval-cmd">{preview}</pre>}
      {approval.warning && !google && <p className="muted approval-note">{approval.warning}</p>}
      {approval.scheduled && (
        <p className="muted approval-note">
          This is a scheduled task. If nobody answers within 10 minutes it is denied and the task
          carries on without it.
        </p>
      )}
      <div className="actions">
        <button
          className="primary"
          disabled={busy}
          onKeyDown={noEnter}
          onClick={() => pick('allow')}
        >
          Approve
        </button>
        {approval.can_always_allow !== false && (
          <button
            disabled={busy}
            onKeyDown={noEnter}
            onClick={() => pick('always_allow')}
            title="Stop asking for this. You can revoke it in Settings → Tool permissions."
          >
            Always allow {approval.always_scope.label}
          </button>
        )}
        <button disabled={busy} onKeyDown={noEnter} onClick={() => pick('reject')}>
          Deny
        </button>
      </div>
    </div>
  );
}
