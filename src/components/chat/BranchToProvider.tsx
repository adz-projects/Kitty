import { useEffect, useRef, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { needsHandoffGate, rememberedChoice, type HandoffChoice } from '@/lib/handoff';
import { TrustIcon } from '@/lib/provider_trust';
import { Dialog } from '@/components/shared/Dialog';
import { useChatStore } from '@/stores/chatStore';
import { useSessionStore } from '@/stores/sessionStore';
import type { ProviderView } from '@/lib/types';
import { setupTitle } from '@/components/settings/setups/setupUtils';

function hostOf(url: string): string {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

/** Move the open chat onto another provider card. A chat stays on its own
    card (decision #24), so this is a branch: the conversation continues in a
    new chat on the target, and the original is left as it was. Moving to a
    less-trusted card goes through the handoff gate first (decision #16).
    `onDone` runs once the new chat is open. */
export function useBranchToProvider(onDone?: () => void) {
  const [gateFor, setGateFor] = useState<{ target: ProviderView; google: boolean } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // At once, where `busy` is known only to the next render: a double click
  // must not make two chats.
  const starting = useRef(false);
  const running = useRef(false);

  const run = async (target: ProviderView, choice: HandoffChoice) => {
    const { sessionId, cwd, title } = useChatStore.getState();
    if (!sessionId || !cwd || running.current) return;
    running.current = true;
    setBusy(true);
    setError(null);
    try {
      const info = await ipc.branchToProvider(sessionId, cwd, target.id, choice === 'keep');
      await useChatStore
        .getState()
        .loadSession(
          info.session_id,
          info.cwd,
          choice === 'keep' && title ? `Branch of ${title}` : undefined,
          target.id,
          target.models[0]
        );
      void useSessionStore.getState().refresh();
      onDone?.();
    } catch (e) {
      setError(String(e));
    } finally {
      running.current = false;
      setBusy(false);
    }
  };

  const start = async (target: ProviderView, current: ProviderView | undefined) => {
    if (starting.current || busy) return;
    starting.current = true;
    setBusy(true);
    try {
      await choose(target, current);
    } finally {
      starting.current = false;
      setBusy(false);
    }
  };

  const choose = async (target: ProviderView, current: ProviderView | undefined) => {
    setError(null);
    const { sessionId } = useChatStore.getState();
    let google = false;
    try {
      google = !!sessionId && (await ipc.googleStaysBehind(sessionId, target.id));
    } catch {
      // Unknown: ask, as for a move to a less trusted provider.
      google = true;
    }
    // A remembered answer was about trust, so it does not answer this.
    if (google) return setGateFor({ target, google });
    if (!needsHandoffGate(current, target)) return run(target, 'keep');
    let remembered: HandoffChoice | null = null;
    try {
      remembered = rememberedChoice((await ipc.getConfig()).handoff_gate_choice);
    } catch {
      // Unreadable config: ask, which is the safe default.
    }
    if (remembered) return run(target, remembered);
    setGateFor({ target, google });
  };

  const gate = gateFor ? (
    <HandoffGateDialog
      target={gateFor.target}
      google={gateFor.google}
      onCancel={() => setGateFor(null)}
      onChoose={(choice, remember) => {
        const { target } = gateFor;
        setGateFor(null);
        if (remember) {
          void ipc.patchConfig({ handoff_gate_choice: choice }).catch((e) => setError(String(e)));
        }
        void run(target, choice);
      }}
    />
  ) : null;

  return { start, busy, error, clearError: () => setError(null), gate };
}

/** Blocking choice before a conversation goes somewhere less trusted: send
    it along, or start clean there. */
export function HandoffGateDialog({
  target,
  google = false,
  onChoose,
  onCancel,
}: {
  target: ProviderView;
  /** Asked because the chat holds things from Google `target` may not read,
      rather than over trust. */
  google?: boolean;
  onChoose: (choice: HandoffChoice, remember: boolean) => void;
  onCancel: () => void;
}) {
  const [remember, setRemember] = useState(false);
  const host = hostOf(target.base_url);
  return (
    <Dialog title={`Send this conversation to ${host}?`} onClose={onCancel} alert>
      <p style={{ margin: 0 }}>
        {google ? (
          <>
            This chat holds things from Google that <strong>{target.name}</strong> (
            {target.info.provider_name}) may not read.
          </>
        ) : (
          <>
            <strong>{target.name}</strong> ({target.info.provider_name}) is less trusted than the
            provider this chat is on.
          </>
        )}{' '}
        Keeping the context sends the whole conversation so far — messages, pasted documents and
        tool results — to <strong>{host}</strong>. Starting clean opens an empty chat there instead.
        Either way this chat stays as it is.
      </p>
      {!google && (
        <label className="check">
          <input
            type="checkbox"
            checked={remember}
            onChange={(e) => setRemember(e.target.checked)}
          />
          <span>Remember my choice (reset it in Settings → Advanced)</span>
        </label>
      )}
      <div className="modal-actions">
        <button onClick={onCancel}>Cancel</button>
        <button onClick={() => onChoose('clean', remember)}>Start clean</button>
        <button className="primary" onClick={() => onChoose('keep', remember)}>
          Keep context (send it)
        </button>
      </div>
    </Dialog>
  );
}

/** Pick a card to branch this chat onto — from the exhausted-credits error
    card, where the chat cannot continue where it is. */
export function BranchProviderDialog({ onClose }: { onClose: () => void }) {
  const [providers, setProviders] = useState<ProviderView[]>([]);
  const sessionProviderId = useChatStore((s) => s.sessionProviderId);
  const flow = useBranchToProvider(onClose);

  useEffect(() => {
    void ipc
      .listProviders()
      .then(setProviders)
      .catch(() => {});
  }, []);

  const current = providers.find((p) => p.id === sessionProviderId);
  const others = providers.filter((p) => p.id !== sessionProviderId && !p.disabled_reason);

  if (flow.gate) return flow.gate;
  return (
    <Dialog title="Continue on another model" onClose={onClose} blocking={flow.busy}>
      <p className="muted" style={{ margin: 0 }}>
        The conversation continues in a new chat on the model you pick. This chat stays as it is.
      </p>
      <div className="provider-choice-list">
        {others.map((p) => (
          <button
            key={p.id}
            className="provider-option"
            disabled={flow.busy}
            title={setupTitle(p)}
            onClick={() => void flow.start(p, current)}
          >
            <TrustIcon tier={p.network_tier} isTrusted={p.is_trusted} />
            <span className="provider-option-name">{p.name}</span>
          </button>
        ))}
        {others.length === 0 && <p className="muted">There is no other model.</p>}
      </div>
      {flow.error && <p className="error">{flow.error}</p>}
      <div className="modal-actions">
        <button onClick={onClose} disabled={flow.busy}>
          {flow.busy ? 'Opening the new chat…' : 'Cancel'}
        </button>
      </div>
    </Dialog>
  );
}
