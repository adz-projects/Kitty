import { CartridgeRunCard } from './CartridgeRunCard';
import { hasLiveRun } from '@/lib/cartridges';
import { useCartridgeStore } from '@/stores/cartridgeStore';
import { useEffect, useState, type ReactElement } from 'react';
import { createPortal } from 'react-dom';
import { ipc, onConfigChanged, onFileDrop, pickFolder } from '@/lib/ipc';
import { humanizeChatError, useChatStore } from '@/stores/chatStore';
import { useResumeStore } from '@/lib/resume';
import { selectBooting, useStackStore } from '@/stores/stackStore';
import { useArtifactsStore } from '@/stores/artifactsStore';
import { ChatTranscript } from './ChatTranscript';
import { Composer } from './Composer';
import { ApprovalPrompt } from './ApprovalPrompt';
import { isAndroid } from '@/lib/platform';
import { mayUseFolders, useAccessStore } from '@/stores/accessStore';
import { useSessionAccessSync } from './FullAccess';
import { useGoogleChatSync } from './GoogleAccounts';
import { FindBar } from './FindBar';
import { SubagentChip } from './SubagentChip';
import { ChatHeaderControls } from './ChatHeaderControls';
import { FileChips } from './FileChips';
import { AttachmentChips } from './AttachmentChips';
import { ClipboardImageChips } from './ClipboardImageChips';
import { PendingAttachmentChips } from './PendingAttachmentChips';
import { ErrorDetail } from '@/components/shared/ErrorDetail';
import { FolderIcon } from '@/components/icons/FolderIcon';
import { AllowedDirsPopover } from '@/components/chat/AllowedDirsPopover';
import { useApprovalStore } from '@/stores/approvalStore';
import { Banner } from '@/components/shared/Banner';
import { BranchProviderDialog } from './BranchToProvider';
import { useBackDismiss } from '@/hooks/useBackDismiss';

/** The shared chat surface used by both the overlay and the full window
    (CLAUDE.md rule 5).
    There used to be a per-session chat/agentic mode here that hid the agent
    chrome and switched to a reading-friendly column. It's gone: the split cost
    a toggle, a dead "thought partner" pill, two system prompts and a fork in
    the drop/paste handling, all to express a distinction the daemon barely
    honored (it only ever widened the sandbox to include `cwd`). The two things
    the chat side did better — collapsing a long paste into a chip, and inlining
    a dropped file's *content* rather than its path — are now simply how the
    composer behaves. */
/** `headerSlot`: where the chat's header row (folder pill, model, effort, ⋯)
    goes. Left out, it heads the chat as usual (the main window). Given, it is
    rendered into that element instead: the overlay passes its title bar, and
    `null` means the title bar is not mounted yet, so nothing is drawn. In the
    title bar only the model and effort pickers are shown: the folder pill and
    the ⋯ menu stay in the main window. */
export function ChatView({ headerSlot }: { headerSlot?: HTMLElement | null } = {}) {
  // Individual slice selectors (not a whole-store `useChatStore()` call) so a
  // change to any one field — e.g. a streamed message delta — re-renders only
  // what consumes it, never the entire chat surface.
  // No `s.messages` subscription here, deliberately: a new array arrives every
  // animation frame while streaming, and everything in this component that
  // depends on the transcript now lives in `ChatTranscript`.
  const busy = useChatStore((s) => s.busy);
  const sessionConcluded = useChatStore((s) => s.sessionConcluded);
  const concludedReason = useChatStore((s) => s.concludedReason);
  const error = useChatStore((s) => s.error);
  const errorType = useChatStore((s) => s.errorType);
  const cwd = useChatStore((s) => s.cwd);
  // This chat's approvals; any other chat's go to `ApprovalModal`.
  const pendingApprovals = useApprovalStore((s) => s.pending);
  const providerHost = useChatStore((s) => s.providerHost);
  const providerOffline = useChatStore((s) => s.providerOffline);
  const checkingConnection = useChatStore((s) => s.checkingConnection);
  const retryConnection = useChatStore((s) => s.retryConnection);
  const providerTier = useChatStore((s) => s.providerTier);
  const sessionProviderId = useChatStore((s) => s.sessionProviderId);
  // Settings → Providers with this chat's card highlighted.
  const openProviderSettings = () =>
    void ipc.openSettings('providers', sessionProviderId ?? undefined);

  const [branching, setBranching] = useState(false);

  // While this chat's provider is unreachable, keep checking; the banner
  // clears itself once it answers (#9).
  useEffect(() => {
    if (!providerOffline) return;
    const t = window.setInterval(() => void useChatStore.getState().retryConnection(), 15_000);
    return () => window.clearInterval(t);
  }, [providerOffline]);
  const warning = useChatStore((s) => s.warning);
  const dismissWarning = useChatStore((s) => s.dismissWarning);
  const compactionNotice = useChatStore((s) => s.compactionNotice);
  const subagents = useChatStore((s) => s.subagents);
  const spectating = useChatStore((s) => s.spectating);
  const spectateReturn = useChatStore((s) => s.spectateReturn);
  const exitSpectate = useChatStore((s) => s.exitSpectate);
  useBackDismiss(isAndroid() && !!spectating && !!spectateReturn, () => void exitSpectate());
  const dismissCompactionNotice = useChatStore((s) => s.dismissCompactionNotice);
  const loopSuspected = useChatStore((s) => s.loopSuspected);
  const dismissLoopWarning = useChatStore((s) => s.dismissLoopWarning);
  const send = useChatStore((s) => s.send);
  const cancel = useChatStore((s) => s.cancel);
  const addDroppedPaths = useChatStore((s) => s.addDroppedPaths);
  const setWorkingDir = useChatStore((s) => s.setWorkingDir);
  const resetWorkingDir = useChatStore((s) => s.resetWorkingDir);
  const isDefaultFolder = useChatStore((s) => s.isDefaultFolder);
  const sessionId = useChatStore((s) => s.sessionId);
  const incomingCopying = useChatStore((s) => s.incomingCopying);
  const bindEvents = useChatStore((s) => s.bindEvents);
  const refreshProvider = useChatStore((s) => s.refreshProvider);
  const newSession = useChatStore((s) => s.newSession);
  const compact = useChatStore((s) => s.compact);
  const loadSession = useChatStore((s) => s.loadSession);
  // WS8 backgrounded-turn lifecycle (a chat this window left is still running):
  const backgroundSession = useChatStore((s) => s.backgroundSession);
  const backgroundTurnToast = useChatStore((s) => s.backgroundTurnToast);
  const dismissBackgroundToast = useChatStore((s) => s.dismissBackgroundToast);
  const startupPhase = useStackStore((s) => s.startupPhase);
  const booting = useStackStore((s) => s.status === 'backend_down' && selectBooting(s));
  const starting = startupPhase !== 'ready' || booting;
  const restoring = useResumeStore((s) => s.restoring !== null);
  // A chat takes no turn while a cartridge runs in it (`CartridgeRunCard`).
  const runGoing = useCartridgeStore((st) => !!sessionId && hasLiveRun(st.runs, sessionId));

  useEffect(() => {
    bindEvents();
    void refreshProvider();
    // A setup's image support can be discovered after the window opened
    // (startup probes run in the background); the save announces it.
    const un = onConfigChanged(() => void refreshProvider());
    return () => void un.then((fn) => fn());
  }, [bindEvents, refreshProvider]);

  // The chat's `outputs` listing, for the cards under its answers (and the
  // drawer, where there is one): loaded when the chat changes, kept current by
  // the drawer's poll and by the end of each turn.
  useEffect(() => {
    if (cwd) void useArtifactsStore.getState().refresh(cwd);
  }, [cwd, sessionId]);

  useEffect(() => {
    const un = onFileDrop((paths) => void addDroppedPaths(paths));
    return () => void un.then((fn) => fn());
  }, [addDroppedPaths]);

  useSessionAccessSync();
  useGoogleChatSync();
  const canSetFolder = useAccessStore((s) => mayUseFolders(s, sessionId));
  const folder = cwd ? cwd.split(/[\\/]/).filter(Boolean).pop() : null;
  const placeHeader = (header: ReactElement) =>
    headerSlot === undefined ? header : headerSlot ? createPortal(header, headerSlot) : null;
  return (
    <div className="chat">
      {/* Android has no chat header at all: the folder pill points at a
          filesystem the user cannot browse, and the controls are hoisted into
          the window header by `ChatWorkspace` rather than costing a second
          header row on a phone-height screen. */}
      {!isAndroid() &&
        placeHeader(
          <div className="chat-header">
            {headerSlot !== undefined ? null : isDefaultFolder ? (
              // No project folder chosen — the "thought partner" state. No folder
              // icon; clicking the pill opens the picker to attach a working dir.
              // Still wrapped: a thought-partner session can have attached files,
              // and those are grants the user should be able to see and withdraw.
              <AllowedDirsPopover sessionId={sessionId}>
                <button
                  className="pill pill-thought-partner"
                  title={
                    canSetFolder
                      ? 'Thinking space — click to set a working directory'
                      : 'Thinking space — this chat’s provider keeps it to its own folder'
                  }
                  disabled={!canSetFolder}
                  onClick={async () => {
                    const dir = await pickFolder();
                    if (dir) await setWorkingDir(dir);
                  }}
                >
                  Thought Partner
                </button>
              </AllowedDirsPopover>
            ) : (
              // A working folder is set: show it, plus an inline reset control
              // that returns the session to the default "thought partner" state
              // without opening the picker.
              <AllowedDirsPopover sessionId={sessionId}>
                <span className="pill pill-folder">
                  <button
                    className="pill-body"
                    title={
                      canSetFolder
                        ? `Working directory: ${cwd} — click to change`
                        : `${cwd} — not in use: this chat’s provider keeps it to its own folder`
                    }
                    disabled={!canSetFolder}
                    onClick={async () => {
                      const dir = await pickFolder();
                      if (dir) await setWorkingDir(dir);
                    }}
                  >
                    <FolderIcon /> {folder ?? 'set folder'}
                  </button>
                  <button
                    className="pill-reset"
                    title="Return to thought partner (clear the working folder)"
                    aria-label="Return to thought partner"
                    onClick={() => void resetWorkingDir()}
                  >
                    ×
                  </button>
                </span>
              </AllowedDirsPopover>
            )}
            {headerSlot !== undefined && <ChatHeaderControls menu={false} />}
          </div>
        )}

      {spectating && spectateReturn && (
        <Banner
          tone="ok"
          actions={
            <button type="button" className="link" onClick={() => void exitSpectate()}>
              Back to chat
            </button>
          }
        >
          Watching <strong>{spectating}</strong> (read-only).
        </Banner>
      )}

      {providerOffline && (
        <Banner
          tone="bad"
          actions={
            <>
              <button
                className="link"
                disabled={checkingConnection}
                onClick={() => void retryConnection()}
              >
                {checkingConnection ? 'Checking…' : 'Check now'}
              </button>
              <button className="link" onClick={openProviderSettings}>
                Provider settings
              </button>
            </>
          }
        >
          Can’t reach {providerHost ?? 'this chat’s provider'}
          {providerTier === 'personal' ? ' — check Tailscale or your connection' : ''}. Kitty checks
          again every 15 seconds.
        </Banner>
      )}

      {warning && (
        <div className="conflict-banner" role="status">
          <span className="status-dot warn" />
          <span style={{ flex: 1 }}>{warning}</span>
          <button className="link" onClick={dismissWarning}>
            Dismiss
          </button>
        </div>
      )}

      {/* Specialists this turn delegated to.

          One chip, not one per delegate: a fan-out is routinely three, and
          three chips wrap onto multiple lines on a phone. The count is the
          useful part; which specialist is which only matters when you want to
          watch one, and that is a desktop affordance.

          A delegate's tool calls never enter this transcript, which is the
          point — so this tray is the only sign the work is happening at all.
          Finished chips clear themselves after a few seconds (see
          `SUBAGENT_LINGER_MS`). */}
      {subagents.length > 0 && (
        <div className="subagent-tray" role="status">
          <SubagentChip subagents={subagents} />
        </div>
      )}

      {compactionNotice && (
        <div className="conflict-banner" role="status">
          <span className="status-dot ok" />
          <span style={{ flex: 1 }}>{compactionNotice}</span>
          <button className="link" onClick={dismissCompactionNotice}>
            Dismiss
          </button>
        </div>
      )}

      {loopSuspected && (
        <div className="conflict-banner" role="status">
          <span className="status-dot warn" />
          <span style={{ flex: 1 }}>
            This response looks like it might be stuck repeating itself — want to cancel it?
          </span>
          <button className="link" onClick={() => void cancel()}>
            Cancel
          </button>
          <button className="link" onClick={dismissLoopWarning}>
            Keep waiting
          </button>
        </div>
      )}

      {backgroundSession && (
        <div className="conflict-banner" role="status">
          <span className="status-dot ok" />
          <span style={{ flex: 1 }}>
            A chat you left is still running in the background — you&apos;ll get a notification when
            it&apos;s done.
          </span>
        </div>
      )}
      {backgroundTurnToast && (
        <div className="conflict-banner" role="status">
          <span className={`status-dot ${backgroundTurnToast.ok ? 'ok' : 'bad'}`} />
          <span style={{ flex: 1 }}>
            {backgroundTurnToast.ok
              ? backgroundTurnToast.title
                ? `"${backgroundTurnToast.title}" finished while you were away.`
                : 'Your previous chat finished in the background.'
              : backgroundTurnToast.title
                ? `"${backgroundTurnToast.title}" failed while you were away.`
                : 'Your previous chat failed in the background.'}
          </span>
          <button
            className="link"
            onClick={() => {
              void loadSession(
                backgroundTurnToast.sessionId,
                backgroundTurnToast.cwd,
                backgroundTurnToast.title ?? undefined
              );
              dismissBackgroundToast();
            }}
          >
            Open chat
          </button>
          <button className="link" onClick={dismissBackgroundToast}>
            Dismiss
          </button>
        </div>
      )}

      <ChatTranscript />
      <FindBar />

      <CartridgeRunCard sessionId={sessionId} />
      {pendingApprovals
        .filter((a) => a.session_id === sessionId)
        .map((a) => (
          <ApprovalPrompt key={a.action_id} approval={a} />
        ))}
      {error && (
        <ErrorDetail
          summary={humanizeChatError(error, errorType ?? undefined)}
          raw={error}
          errorType={errorType ?? undefined}
          onNewSession={() => void newSession()}
          onOpenProviderSettings={openProviderSettings}
          onBranchProvider={sessionId ? () => setBranching(true) : undefined}
        />
      )}
      {branching && <BranchProviderDialog onClose={() => setBranching(false)} />}
      {incomingCopying && (
        <div className="conflict-banner" role="status">
          <span className="status-dot ok" />
          <span style={{ flex: 1 }}>Copying shared files into chat…</span>
        </div>
      )}
      <AttachmentChips />
      <FileChips />
      <ClipboardImageChips />
      <PendingAttachmentChips />
      {starting && (
        <p className="muted startup-phase-banner">
          {startupPhase === 'warming_model' ? 'Warming model…' : 'Starting…'}
        </p>
      )}
      {/* Distinct from the disabled composer's own "Chat concluded."
          placeholder (release-fixes item 28) — that's easy to miss as a "why
          can't I type" signal on its own, especially scrolled past a long
          conversation. Shown regardless of whether an error card above also
          explains *why* (e.g. context_exceeded) — this confirms the current
          *state* right next to the input the user is looking at. */}
      {sessionConcluded && (
        <p className="chat-concluded-banner muted">
          {concludedReason === 'context_exceeded' ? (
            <>
              {/* Compacting is what actually fixes an overflow, and it keeps
                  the conversation — so it leads. Starting fresh stays
                  available, but it should not be the only way out: finding
                  `/compact` by hand was the workaround, not the design. */}
              This chat filled the model&apos;s context window.{' '}
              <button type="button" className="link" onClick={() => void compact()}>
                Compact and continue
              </button>
              , or{' '}
              <button type="button" className="link" onClick={() => void newSession()}>
                start a new chat
              </button>
              .
            </>
          ) : (
            <>
              This chat has ended.{' '}
              <button type="button" className="link" onClick={() => void newSession()}>
                Start a new chat
              </button>{' '}
              to continue.
            </>
          )}
        </p>
      )}
      <Composer
        onSend={(t, opts) => void send(t, opts)}
        onStop={() => void cancel()}
        disabled={busy}
        concluded={sessionConcluded}
        sendBlocked={starting || restoring || runGoing}
        spectating={spectating}
        footerControls={headerSlot === undefined ? <ChatHeaderControls /> : undefined}
      />
    </div>
  );
}
