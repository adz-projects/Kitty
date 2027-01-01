import { useEffect } from 'react';
import { ipc, onConfigChanged, onSessionAccess } from '@/lib/ipc';
import { useAccessStore } from '@/stores/accessStore';
import { useChatStore } from '@/stores/chatStore';
import { useGoogleChatStore } from '@/stores/googleChatStore';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { WarningIcon } from '@/components/icons/WarningIcon';

/** Keep the open chat's access current (or that of the chat about to be
    started): read when the chat or its model changes, when a provider is
    saved, and when another window changes it. */
export function useSessionAccessSync() {
  const sessionId = useChatStore((s) => s.sessionId);
  const providerId = useChatStore((s) => s.sessionProviderId);
  const model = useChatStore((s) => s.model);
  const refresh = useAccessStore((s) => s.refresh);
  useEffect(() => {
    void refresh(sessionId);
    const config = onConfigChanged(() => void refresh(sessionId));
    const access = onSessionAccess((id) => {
      if (id === sessionId) void refresh(sessionId);
    });
    return () => {
      void config.then((off) => off());
      void access.then((off) => off());
    };
  }, [sessionId, providerId, model, refresh]);
}

async function change(sessionId: string, full: boolean) {
  if (full) {
    const google = !!useGoogleChatStore.getState().bySession[sessionId]?.some((a) => a.on);
    const ok = await confirmDialog({
      title: 'Give this chat full access?',
      message: `Until you take it back, this chat’s model can read, change, move and delete files anywhere you can, run programs, and use specialists, memory${
        google ? ', every service of this chat’s Google accounts' : ''
      } and every MCP server, without asking and whatever its provider’s permissions say. What it reads is sent to that provider. Your keys, Kitty’s own files, commands that look dangerous, ${
        google ? 'anything in Google that reaches other people or is deleted, ' : ''
      }and plans still ask. A branch of this chat starts without it.`,
      confirmLabel: 'Give full access',
      danger: true,
    });
    if (!ok) return;
  }
  try {
    await useAccessStore.getState().setFull(sessionId, full);
  } catch (e) {
    useChatStore.setState({ warning: `Could not change this chat’s access: ${String(e)}` });
  }
}

/** The ⋯ menu's switch: full access for this one chat. Shown only where its
    provider limits something, or it is already on. */
export function FullAccessToggle({ onDone }: { onDone: () => void }) {
  const sessionId = useChatStore((s) => s.sessionId);
  const access = useAccessStore((s) => (sessionId ? s.bySession[sessionId] : undefined));
  const providerId = useChatStore((s) => s.sessionProviderId);
  if (!sessionId || !access || !(access.limited || access.full)) return null;
  return (
    <>
      <button
        className={`status-badge${access.full ? ' status-badge-warn' : ''}`}
        role="menuitemcheckbox"
        aria-checked={access.full}
        onClick={() => {
          onDone();
          void change(sessionId, !access.full);
        }}
        title={
          access.full
            ? 'This chat ignores its provider’s permissions. Click to go back to them.'
            : 'Let this one chat do everything, whatever its provider’s permissions say.'
        }
      >
        {access.full ? 'Take back full access' : 'Give full access…'}
      </button>
      <button
        className="status-badge"
        role="menuitem"
        onClick={() => {
          onDone();
          void ipc.openSettings('providers', providerId ?? undefined).catch(() => {});
        }}
        title="What this provider’s models may do, in every chat"
      >
        Provider permissions
      </button>
    </>
  );
}

/** Says, beside the model's name, that a chat has full access. Pressing it
    takes it back. */
export function FullAccessBadge() {
  const sessionId = useChatStore((s) => s.sessionId);
  const full = useAccessStore((s) => (sessionId ? s.bySession[sessionId]?.full : false));
  if (!sessionId || !full) return null;
  return (
    <button
      className="status-badge status-badge-warn full-access-badge"
      onClick={() => void change(sessionId, false)}
      title="This chat’s model can do everything without asking. Click to go back to its provider’s permissions."
      aria-label="Full access is on. Take it back."
    >
      <WarningIcon /> <span className="full-access-label">Full access</span>
    </button>
  );
}
