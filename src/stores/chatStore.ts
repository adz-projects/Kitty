// Chat render state. Assembled live from `chat://*` events; the durable
// conversation lives in goosed (CLAUDE.md rule 3). The assembly is turn-aware so
// it handles both live prompting and full-conversation replay on session/load.

import { mayUseFolders, useAccessStore } from './accessStore';
import { create } from 'zustand';
import {
  ipc,
  onAdoptSession,
  onChatError,
  onClipboardAttach,
  onCompaction,
  onContextBudget,
  onComplete,
  onMessageDelta,
  onEffortDetected,
  onProviderActivated,
  onProviderHealth,
  onChatNotice,
  onSessionRenamed,
  onReasoningDelta,
  onSessionDeleted,
  onSessionsCleared,
  onTidyDone,
  onSessionTitle,
  onSubagentStatus,
  onToolCall,
  onMemoryRecall,
  onUserMessage,
  onSuperseded,
  pickSavePath,
} from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { modelAcceptsImages } from '@/lib/vision_models';
import { changedEntries, outputEntryOf, outputKey, toOutputRef } from '@/lib/outputs';
import { listOutputs, snapshotOutputs, useArtifactsStore } from './artifactsStore';
import { useApprovalStore } from './approvalStore';
import { useCartridgeStore } from './cartridgeStore';
import { hasLiveRun, runDelivering } from '@/lib/cartridges';
import type {
  NetworkTier,
  OutputSnapshotEntry,
  PathInfo,
  ProviderView,
  SessionAllowedDirs,
  SessionInfo,
  SubagentStatusEvent,
  ThinkingEffort,
  ToolCallUpdate,
} from '@/lib/types';

import {
  isConnectivityError,
  isProviderScopedError,
  stripPromptPreamble,
  stripRecipeWrapper,
  stripInternalMarkers,
} from './chat/errorUtils';
import { hasRepetitionLoop, splitLeakedThinkTag } from './chat/loopGuards';
import {
  closeOpen,
  deriveArtifact,
  extractGooseToolMeta,
  findMatchingProvider,
  isImageFileName,
  isAutoSpecialistCollection,
  isStragglerAssistantMessage,
  hasSomethingToSend,
  resumeText,
  untrustedWarning,
} from './chat/messageUtils';
import type { Attachment, Message, OutputRef, PendingImage, ToolCall } from './chat/types';
import { noticeText } from './chat/notices';

export * from './chat/errorUtils';
export * from './chat/loopGuards';
export * from './chat/messageUtils';
export * from './chat/types';

interface ChatState {
  sessionId: string | null;
  cwd: string | null;
  /** True when `cwd` is a private per-chat folder (no explicit working
      directory chosen). The chat header renders this as "thought partner"
      rather than a folder pill. Derived server-side (`SessionInfo`), refreshed
      on create/load/setWorkingDir/reset. */
  isDefaultFolder: boolean;
  /** Monotonic session-switch counter (WS8): bumped at the START of every
      session-changing action (newSession/loadSession), so an in-flight
      `loadSession` replay that finishes after the user already moved on to a
      new session can detect it's stale (`epoch !== get().sessionEpoch`) and
      skip applying its captured replay state — otherwise "New Chat" clicked
      mid-replay gets clobbered by the old session's completion set. */
  sessionEpoch: number;
  /** A session this window abandoned mid-turn whose generation is still
      running in the background (WS8: we deliberately keep background turns
      running when the user moves on). Non-null → a subtle "still running"
      indicator renders; cleared when that turn's `chat://complete`/`chat://error`
      arrives (surfacing a completion toast instead). */
  backgroundSession: { sessionId: string; cwd: string; title: string | null } | null;
  /** Completion toast for a backgrounded turn (see `backgroundSession`) — the
      user gets told their abandoned chat finished and can jump back to it.
      `ok` distinguishes a clean completion from a failure. */
  backgroundTurnToast: {
    sessionId: string;
    cwd: string;
    title: string | null;
    ok: boolean;
  } | null;
  /** The session's original chat folder, captured once at creation/load
      time — the approval check's fallback scope (with `cwd`) until
      `sessionGrants` has loaded. */
  chatDir: string | null;
  /** Everything this session is allowed to touch, as the *daemon* sees it —
      `chat_dir`/`cwd` plus every working folder set during the session and
      every file the user attached to a turn.

      Approval decisions use the same grants, but in Rust: `approvals.rs`.
      Refreshed wherever
      the grant set can change (session create/load/adopt, and after a send
      that carried attachments).

      Kept deliberately separate from `chatDir`/`cwd`: those are render state
      for the header pill, this is the authorization view. */
  sessionGrants: SessionAllowedDirs | null;
  title: string | null;
  /** Reasoning-effort control for the active session (Round-7) — `null` when
      the active model doesn't support effort control at all (a single-option
      "off"-only model, per `parse_thinking_effort` in commands/session.rs).
      Live, per-session, no goosed restart. */
  thinkingEffort: ThinkingEffort | null;
  /** True only during the async gap in `newSession()` between the optimistic
      clear and the real `session/new` response landing (Round: header-delay
      fix). `thinkingEffort` is deliberately *not* cleared during this gap
      (it keeps showing the outgoing session's value, which is usually still
      correct for a fresh session on the same provider) — this flag instead
      gates *interactivity* on `EffortPicker` so a click can't act on a
      session id that doesn't exist yet. */
  creatingSession: boolean;
  messages: Message[];
  droppedFiles: PathInfo[];
  attachments: Attachment[];
  pendingImages: PendingImage[];
  /** Raw paths currently being inspected/read by `addDroppedPaths`, before
      they land in `droppedFiles`/`attachments`/`pendingImages` — drives a
      placeholder "attaching…" chip so a large file or a cold session-create
      (chat-only mode's binary-file path needs a real session first) doesn't
      look like nothing happened. Cleared (per-path) once that file's own
      processing finishes, success or failure. */
  pendingAttachments: string[];
  busy: boolean;
  /** The goosed-level `providerId`/`modelId` (from `session/list`'s `_meta`,
      see `SessionSummary`) the CURRENTLY loaded session was last used with —
      not necessarily a Kitty provider profile id, since goosed has no
      concept of Kitty's multi-profile abstraction. `null` when unknown
      (a session predating this metadata) or not applicable (brand-new
      session, always on the currently-active provider). Kept in state
      (not just a one-off `loadSession` param) so `reloadCurrent()` can
      recompute `sessionConcluded` without the caller re-supplying it. */
  sessionProviderId: string | null;
  sessionModelId: string | null;
  /** True when the loaded session's stored provider/model (above) doesn't
      match ANY current Kitty provider profile — e.g. the profile was
      deleted since this chat was last used. The composer disables and shows
      "Chat concluded." instead of blocking on a provider Kitty can't
      restore. History still replays normally; only new sends are blocked. */
  sessionConcluded: boolean;
  /** Why the session concluded, when it was an error rather than a replayed
      already-ended session. `'context_exceeded'` is the one reason a
      successful `/compact` can undo, so the banner offers that as the action
      instead of only "start a new chat" — which is what the user was left to
      discover by hand. */
  concludedReason: 'context_exceeded' | null;
  /** True only while `loadSession` is actively replaying a resumed
      conversation (Round-7 perf fix). The message list renders a lightweight
      placeholder instead of the real list while this is true — a long
      session's replay fires one `chat://*` event per historical turn/tool-call
      with no batching, and rendering (and re-scrolling) the growing list on
      every single one of those was the actual bottleneck, not the replay
      itself (goosed streams the whole thing before `session/load`'s ACP
      response even returns). `messages` still accumulates normally underneath;
      nothing subscribes to render it until this flips back to `false`, so the
      final render is one clean paint instead of hundreds of incremental ones. */
  replaying: boolean;
  error: string | null;
  /** Structured classification of `error`, set only by `onChatError` (a
      BigTiny `provider_error` event) — e.g. "context_exceeded" |
      "insufficient_credits". Kept separate from `error` rather than
      changing its shape, since ~30 call sites set `error: String(e)` from
      plain catch blocks and have no classification to offer. */
  errorType: string | null;
  // Active-provider derived state (Phase 9/10)
  providerTier: NetworkTier | null;
  providerHost: string | null;
  providerOffline: boolean;
  /** True while a manual "Retry connection check" (ChatView's banner) is in flight. */
  checkingConnection: boolean;
  isTrusted: boolean;
  model: string | null;
  /** Active provider's display name, for the per-response metrics line (Round-3 item 2). */
  providerName: string | null;
  /** The active provider profile's manual "accepts images" override. Widens
      `supportsImages`'s name-based detection; see `modelAcceptsImages`. */
  providerSupportsVision: boolean;
  /** The backend's detected verdict on image support for the active model
      (`ProviderView.accepts_images`), tri-state: `null` = nobody answered, so
      fall back to name patterns. Kept separate from
      `providerSupportsVision` (the manual override) because a detected
      `false` is allowed to narrow while the override only widens — see
      `modelAcceptsImages`. */
  providerAcceptsImages: boolean | null;
  /** Whether the active provider can call tools at all — drives how a dropped
      file is handed over (path vs. inlined content).
      Derived client-side from the provider type because the daemon exposes no
      capability route for it. The in-process llama.cpp engine is the only
      provider that can't: `LocalProvider::chat_completion` drops any tools it
      is given. Delete this derivation, not the field, once that changes. */
  providerHasTools: boolean;
  /// Non-blocking notice (e.g. attaching to an untrusted provider). Round-2 item 13.
  warning: string | null;
  /** BigTiny folded older history into its background memory summary
      (`chat://compaction`, from `bigtiny/agent/compaction.py`). Purely
      informational — nothing to act on, just lets the user know context
      isn't silently growing forever. */
  compactionNotice: string | null;
  /** Stop/Force-Stop phase (Round-5). `null` = not stopping. `'stopping'` =
      Stop was clicked, cancel notification sent, waiting out the grace period
      for goosed to actually end the turn. `'forceable'` = grace elapsed with no
      completion, so the user can Force-Stop to hard-reset. */
  stopPhase: 'stopping' | 'forceable' | null;
  /** Session whose in-flight turn was force-stopped (Round-5): late stream
      events for it are ignored (see `forActive`) until the next `send()` starts
      a fresh turn, so the UI doesn't resume "typing" after a force-stop. */
  abandonedSession: string | null;
  /** True once `hasRepetitionLoop` detects the current turn looking stuck in a
      repetition loop — surfaced as a suggestion to cancel, never an automatic
      cancel (the user decides). Reset when a fresh turn starts or the turn
      ends. */
  loopSuspected: boolean;
  /** Specialists this turn delegated to, in the order they started.
      Cleared when a fresh turn starts, not when one ends: a delegate's report
      is part of the answer the user is reading, so the strip has to survive
      the turn that produced it. */
  /** Non-null when this window is *watching* a delegate rather than hosting a
      conversation — the specialist's name, from the spectate handoff. A
      delegate answers to the turn that spawned it and runs unattended by
      design (its `hitl_policy` is set at spawn), so a user turn typed into its
      transcript would corrupt the report its parent is blocked on. The
      composer is disabled for the window's whole life; there is no way out of
      this mode except closing it. */
  spectating: string | null;
  /** On Android, the parent chat to return to when leaving an in-window
      specialist/research spectate view. */
  spectateReturn: {
    sessionId: string;
    cwd: string;
    title: string | null;
    providerId: string | null;
    modelId: string | null;
  } | null;
  subagents: SubagentStatusEvent[];
  bindEvents: () => void;
  dismissWarning: () => void;
  dismissCompactionNotice: () => void;
  /** Dismiss the backgrounded-turn completion toast (see `backgroundTurnToast`). */
  dismissBackgroundToast: () => void;
  /** Manually compact the current session's context (`/compact`): forces the
      daemon to fold the oldest un-compacted exchanges into its memory slots,
      regardless of the automatic token threshold, then surfaces a notice with
      what was folded. No-op when there's no active session. */
  compact: () => Promise<void>;
  /** Optionally pass an already-fetched provider list (e.g. from
      `loadSession`, which needs one anyway) to skip a redundant
      `listProviders` round-trip. */
  refreshProvider: (providers?: ProviderView[]) => Promise<void>;
  branch: (uiIndex: number) => Promise<void>;
  regenerate: (assistantIndex: number) => Promise<void>;
  addPastedText: (text: string, label?: string) => void;
  removeAttachment: (id: string) => void;
  /** Toggle an attachment's "Remember this" pin (memorabilia force-promote). */
  toggleAttachmentPinned: (id: string) => void;
  addPendingImage: (mime: string, dataUrl: string) => void;
  /** Text for the composer to take up (something shared into Kitty); the
      composer clears it once used. */
  composerPrefill: string | null;
  setComposerPrefill: (text: string | null) => void;
  /** True while draining Android shared content URIs into Kitty's inbox. */
  incomingCopying: boolean;
  removePendingImage: (id: string) => void;
  exportSession: (upToIndex?: number) => Promise<void>;
  newSession: (cwd?: string) => Promise<void>;
  ensureSession: () => Promise<string>;
  /** `providerId`/`modelId` come from the session's `SessionSummary` (sidebar
      list metadata) — pass them when resuming a session from the sidebar so
      Kitty can restore the provider it was last used with (see
      `sessionConcluded` above). Omit for a same-session reload/handoff,
      where the stored values (if any) are reused automatically. */
  loadSession: (
    sessionId: string,
    cwd: string,
    title?: string,
    providerId?: string,
    modelId?: string
  ) => Promise<void>;
  reloadCurrent: () => Promise<void>;
  /** `debate`: the turn was sent with `/debate` (`bigtiny::debate`). */
  send: (
    text: string,
    opts?: {
      debate?: boolean;
      /** A cartridge command (`/critique`, `/deepresearch`, ...): the engine
          runs it in this chat instead of a turn (`lib/cartridges`). */
      cartridge?: string;
      tidy?: boolean;
      schedule?: boolean;
      ssh?: boolean;
    }
  ) => Promise<void>;
  cancel: () => Promise<void>;
  /** Hard-reset a stuck turn the user chose to force-stop (Round-5): clears
      `busy`, ends the in-flight message, and abandons the turn so late events
      are ignored. Only meaningful once `stopPhase === 'forceable'`. */
  forceStop: () => void;
  /** Clear the runaway-repetition suspicion flag (see `loopSuspected` below) —
      called when the user dismisses the suggestion, or when a fresh turn
      starts. Does not itself cancel anything; only `cancel()`/`forceStop()`
      do that, and only when the user actually chooses to. */
  dismissLoopWarning: () => void;
  /** Set the active session's reasoning effort (Round-7) — live, no goosed
      restart. No-op if there's no active session or effort control isn't
      available for the active model. */
  setThinkingEffort: (value: string) => Promise<void>;
  addDroppedPaths: (paths: string[]) => Promise<void>;
  removeDroppedPath: (path: string) => void;
  setWorkingDir: (folder: string) => Promise<void>;
  /** "Return to thought partner" — repoint the session back to a private
      per-chat folder (the default state), clearing the chosen working folder. */
  resetWorkingDir: () => Promise<void>;
  /** Re-read `sessionGrants` from the daemon. Best-effort: a failure leaves
      the previous value in place rather than clearing it. */
  refreshSessionGrants: () => Promise<void>;
  /** Open a delegate's transcript read-only (Settings-free "watch this
      specialist" window). Loads the session exactly as a resume would, then
      latches `spectating` so nothing can be sent into it. */
  spectateSession: (
    sessionId: string,
    specialist: string,
    providerId?: string,
    modelId?: string
  ) => Promise<void>;
  /** On Android, return from in-window spectate back to the parent chat. */
  exitSpectate: () => Promise<void>;
  adoptSession: (info: {
    session_id: string;
    cwd: string;
    /** Present when handed off mid-turn (Expand while streaming) — the
        overlay's own live render state at the moment of handoff, applied
        after the replay since `session/load` doesn't reliably include an
        in-progress turn's not-yet-committed partial content. */
    messages?: Message[];
  }) => Promise<void>;
  /** Adopt a background run started from the minimal overlay and atomically
      drain its buffered events so zero tokens are lost or reordered. */
  adoptOverlayRun: (info: {
    session_id: string;
    cwd: string;
    thinking_effort?: ThinkingEffort | null;
    is_default_folder?: boolean;
    provider_id?: string | null;
    model_id?: string | null;
  }) => Promise<void>;
  /** Hand the current session off to the main window (the overlay's "Expand"
      button). Resets local session state afterward so reopening the overlay lands on
      a blank composer instead of the just-expanded conversation (Round-4
      item 7) — no new goosed session is created here; `ensureSession()`
      lazily makes one on the overlay's next send(). */
  handOffToMain: () => Promise<void>;
  /** Manual re-check of the active provider (the "can't reach" banner's Retry
      button) — reuses the same backend health-check the provider-switch gate
      uses, rather than any background polling. Clears `providerOffline` on
      success. */
  retryConnection: () => Promise<void>;
}

let bound = false;
// While a newly opened full Kitty window is draining a background overlay run,
// live `chat://*` events for that session are queued here and replayed right
// after `drainOverlayRun` returns, guaranteeing zero dropped/reordered events.
let overlayDrainTarget: string | null = null;
let overlayDrainQueue: { event: string; payload: unknown }[] = [];
// Timestamp of the most recent send() call, for the per-response duration
// metric (Round-3 item 2) — module-level like `bound`/`msgSeq` below, since
// there's only ever one in-flight prompt per active session.
let lastSentAt: number | null = null;
// Provider/model actually active at the moment send() fired (Round-4 info
// button) — captured here rather than read from live store state in
// onComplete, since the user can switch providers while a response is still
// streaming; that would otherwise attribute the response to the wrong model.
let lastSentProvider: string | null = null;
let lastSentModel: string | null = null;
// The `outputs` signature taken when the running turn began (`beginTurnOutputs`).
let turnOutputs: { sessionId: string; cwd: string; before: OutputSnapshotEntry[] } | null = null;
// Grace-period timer between "Stop" and offering "Force Stop" (Round-5).
// Module-level like the fields above — one in-flight turn per active session.
const STOP_GRACE_MS = 12_000;
let stopGraceTimer: ReturnType<typeof setTimeout> | null = null;
const clearStopGrace = () => {
  if (stopGraceTimer) {
    clearTimeout(stopGraceTimer);
    stopGraceTimer = null;
  }
};
// A finished specialist chip lingers this long before it disappears, so a
// failure is noticeable without the tray becoming a permanent fixture of the
// turn. Per-delegate timers, keyed by child session id: a second frame for one
// delegate must reschedule rather than stack a second deletion, and every
// place that resets `subagents` has to cancel them or a timer armed in the
// previous turn fires into the next one and deletes a chip that is still live.
const SUBAGENT_LINGER_MS = 5_000;
const subagentTimers = new Map<string, ReturnType<typeof setTimeout>>();
const clearSubagentTimers = () => {
  for (const t of subagentTimers.values()) clearTimeout(t);
  subagentTimers.clear();
};
/** The empty tray, with any pending disappear-timers cancelled. Used wherever
    `subagents` is reset so a timer armed last turn cannot delete a live chip
    in the next one. Exported for tests, which need the real reset rather than
    a bare `setState({ subagents: [] })` that would leave the timers armed. */
export const resetSubagents = (): SubagentStatusEvent[] => {
  clearSubagentTimers();
  return [];
};

/** Fold one `chat://subagent-status` frame into the tray, and schedule the
    chip's disappearance once its delegate has finished.
 *
 *  Split out of the event listener so it can be tested without Tauri: the
 *  listener is only a `forActive` guard in front of this. */
export function applySubagentStatus(e: SubagentStatusEvent) {
  useChatStore.setState((st) => {
    // Keyed by the delegate's own session, so a `started` frame is replaced in
    // place by its `completed`/`failed` rather than stacking up three rows for
    // one specialist.
    const rest = st.subagents.filter((s) => s.child_session_id !== e.child_session_id);
    return { subagents: [...rest, e] };
  });

  // A finished delegate stays visible briefly, then goes. Reschedule rather
  // than add: `completed` can follow `failed` on a retry, and two timers for
  // one chip would delete whatever replaced it.
  const existing = subagentTimers.get(e.child_session_id);
  if (existing) {
    clearTimeout(existing);
    subagentTimers.delete(e.child_session_id);
  }
  if (e.status === 'completed' || e.status === 'failed') {
    const timer = setTimeout(() => {
      subagentTimers.delete(e.child_session_id);
      useChatStore.setState((st) => ({
        subagents: st.subagents.filter((s) => s.child_session_id !== e.child_session_id),
      }));
    }, SUBAGENT_LINGER_MS);
    subagentTimers.set(e.child_session_id, timer);
  }
}

let msgSeq = 0;
const newId = () => `m${Date.now()}_${++msgSeq}`;

// Synchronous in-flight guard for turn submission (Round-WS8): `busy` is
// committed only after several awaits (ensureSession, image reads, …), so a
// rapid double-submit (double-Enter) could both pass the `!busy` gate and
// enqueue two prompts. This flag is set before ANY await and cleared in a
// `finally`, so duplicates are impossible even within the same tick. Shared
// by `send` and `regenerate` (each holds it
// for its whole prepare-then-send sequence, so a concurrent plain send can't
// slip in between).
let sendInFlight = false;

// Dedupes concurrent session-creation requests (Round-7): `newSession()`
// clears the UI optimistically before awaiting `ipc.newSession`, so a
// concurrent `send()` (user types+sends before that await resolves) sees
// `sessionId === null` and calls `ensureSession()` → `newSession()` again.
// Without this, that would fire a second real `ipc.newSession` call and
// orphan one of the two goosed sessions. Module-level like the fields above.
let pendingNewSession: Promise<SessionInfo> | null = null;
function getOrCreateSession(cwd?: string): Promise<SessionInfo> {
  if (!pendingNewSession) {
    pendingNewSession = ipc.newSession(cwd).finally(() => {
      pendingNewSession = null;
    });
  }
  return pendingNewSession;
}

// Set whenever `onSessionDeleted` tears down *this window's own* active
// session (see that handler below). goosed briefly races on its own side
// right after `session/delete` — the very next `session/new` on the same
// connection can come back "resource not found" even though the new
// session has nothing to do with the deleted one. Real, observed bug:
// Delete-the-chat-you're-in followed by New Chat surfaced that transient
// error to the user instead of just working on a silent retry.
let recentOwnSessionDeleteAt = 0;
const OWN_DELETE_RETRY_WINDOW_MS = 3000;

export const useChatStore = create<ChatState>((rawSet, rawGet) => {
  // Batching for a resumed chat's replay: while `batch` is set, every `set`
  // applies to it instead of the store, and the result is committed in one
  // store write. A replay is processed synchronously, so nothing else can
  // write the store in between.
  let batch: ChatState | null = null;
  const set: typeof rawSet = ((partial: unknown, replace?: boolean) => {
    if (batch) {
      const p =
        typeof partial === 'function'
          ? (partial as (s: ChatState) => Partial<ChatState>)(batch)
          : (partial as Partial<ChatState>);
      batch = replace ? (p as ChatState) : { ...batch, ...p };
      return;
    }
    (rawSet as (p: unknown, r?: boolean) => void)(partial, replace);
  }) as typeof rawSet;
  const get = (): ChatState => batch ?? rawGet();
  const runBatched = (fn: () => void) => {
    batch = rawGet();
    try {
      fn();
    } finally {
      const result = batch;
      batch = null;
      rawSet(result);
    }
  };
  // The live listeners for the events a replay carries, registered by
  // `bindEvents`, so a resumed chat's transcript is applied by exactly the
  // code that applies a live turn.
  const replayHandlers = new Map<string, (payload: never) => void>();
  // Inline a *user-attached* file's content rather than sending a path, so a
  // provider with no filesystem tools can still see it (see
  // `addDroppedPaths`, which decides which handoff a drop gets). Distinct
  // from the model's own scoped tool use, which is permitted inside the chat
  // folder.
  //
  // Real, observed bug this fixes: images used to fall into the same "binary,
  // can't inline as text" bucket as any other non-UTF8 file, landing as a
  // vague "[Attached file ... contents not inlined]" placeholder with no
  // actual image data and no path either. The model, unable to see the image
  // but told one exists, would try a filesystem tool to go find it — which
  // `decideChatApproval` always declines (the file is outside the chat's own
  // folder), surfacing as "the file is outside its working directory." Images
  // need no filesystem access at all: they go through the exact same native
  // ACP image-content-block path already used for agentic-mode drops and
  // clipboard-pasted images (`pendingImages`/`addPendingImage`), just reached
  // from chat mode's attach flow too now.
  //
  // Genuinely non-inlinable non-image binaries (PDF, DOCX, …) can't be turned
  // into real text content here (that would need real text extraction, out
  // of scope for this fix) — but a real chat-capable model may well have its
  // own document-reading tool for exactly this file type (confirmed via a
  // real captured thought trace: the model correctly identified it had a
  // `.docx`-capable tool available, but the file wasn't on disk anywhere it
  // could reach). So instead of just telling the model to give up, the file
  // is copied into the session's own working directory — the one folder
  // `decideChatApproval` already permits chat-mode tool access to — so the
  // model's own tool can genuinely open it there.

  /** Resolve dropped/picked paths to ones the app and the model can actually
      open, preserving the order they arrived in. Folders are left alone —
      nothing is copied for them, and a working directory chosen from a drop is
      the user's explicit choice of location.

      Best-effort: if staging fails the originals are used, which is exactly
      the behaviour this replaces. Never a reason to drop an attachment. */
  const stageAttachments = async (infos: PathInfo[]): Promise<PathInfo[]> => {
    const files = infos.filter((f) => !f.is_dir);
    if (!files.length) return infos;
    try {
      // A real session (and therefore a working directory) has to exist before
      // anything can be copied into it — a file can be attached before the
      // first message of a brand-new chat is ever sent.
      await get().ensureSession();
      const cwd = get().cwd;
      if (!cwd) throw new Error('no working directory yet');
      const staged = await ipc.stageAttachments(
        files.map((f) => f.path),
        cwd
      );
      // Keyed by the path that went in, so the chips keep the order the user
      // dropped them in rather than being regrouped files-after-folders.
      const byOriginal = new Map(
        staged.map((r) => [
          r.original_path,
          { path: r.path, name: r.name, is_dir: false, exists: true } as PathInfo,
        ])
      );
      return infos.map((f) => byOriginal.get(f.path) ?? f);
    } catch (e) {
      console.warn('stageAttachments failed; using the original paths', e);
      return infos;
    }
  };

  const inlineFileAsAttachment = async (f: PathInfo) => {
    if (f.is_dir) return;
    if (isImageFileName(f.name)) {
      try {
        const file = await ipc.readFileAny(f.path);
        get().addPendingImage(file.mime ?? 'image/png', file.content);
      } catch (e) {
        set({ error: String(e) });
      }
      return;
    }
    try {
      const file = await ipc.readFileAny(f.path);
      if (file.kind === 'text') {
        get().addPastedText(file.content, f.name);
        return;
      }
      // Ensure a real session (and therefore a real working directory)
      // exists before copying into it — a file can be attached before the
      // first message of a brand-new chat is ever sent.
      await get().ensureSession();
      const cwd = get().cwd;
      try {
        if (!cwd) throw new Error('no working directory yet');
        const copiedName = await ipc.copyFileIntoChatFolder(f.path, cwd);
        get().addPastedText(
          `[Attached file "${copiedName}" (${file.mime ?? 'binary'}) has been saved to your ` +
            `working directory as "${copiedName}" — its contents couldn't be extracted as plain ` +
            `text, so use your own file tools to open "${copiedName}" directly if you need to see ` +
            `inside it.]`,
          copiedName
        );
      } catch {
        // Best-effort fallback: if the copy itself fails (disk full,
        // permissions, etc.), don't leave the model to guess at a path that
        // was never going to work anyway.
        get().addPastedText(
          `[Attached file "${f.name}" (${file.mime ?? 'binary'}) — its contents couldn't be ` +
            `extracted as text and the file itself couldn't be made available to you either. You ` +
            `have no file-system access to it in this chat — don't attempt to open, read, or ` +
            `locate it with a tool. Just let the user know you can't view this file.]`,
          f.name
        );
      }
    } catch (e) {
      set({ error: String(e) });
    }
  };

  // --- Streaming-delta coalescing (Round-5 Batch 5) -------------------------
  // A fast provider emits an `agent_message_chunk` per token; applying each one
  // as its own `set()` re-renders the (growing) markdown message on every
  // token, saturating the webview's single JS thread so even a click — e.g.
  // Expand — isn't handled until the stream drains (diagnosed live: a 1500-
  // delta burst delayed a window op ~3s vs ~4ms idle). So buffer text/reasoning
  // deltas and apply them in one `set()` per animation frame. Ordering with
  // non-delta events (tool cards, completion) is preserved by flushing
  // synchronously at the start of those handlers; session resets discard the
  // buffer so a stale turn's tail never leaks into a new one.
  let pendingText = '';
  let pendingReasoning = '';
  let flushHandle: ReturnType<typeof requestAnimationFrame> | null = null;
  // See `splitLeakedThinkTag` — once a leaked `</think>` marker has been
  // found and corrected for the message currently streaming, stop
  // re-checking, so a later, legitimate mention of that same literal
  // substring in the real answer is never mistaken for another leak.
  let thinkLeakResolved = false;
  // How far into the streaming message's text we have already looked for a
  // leaked `</think>`. Without this the check re-scanned the *whole*
  // accumulated message every animation frame — and because the common case is
  // that there is no leak at all, `thinkLeakResolved` never short-circuits it,
  // so a long turn paid an O(n) scan per frame: O(n²) over the turn.
  let thinkLeakScanned = 0;
  const THINK_CLOSE = '</think>';
  // See the repetition-loop check in `flushDeltas`.
  const LOOP_CHECK_INTERVAL_MS = 500;
  let lastLoopCheck = 0;

  const resolveThinkLeak = (
    text: string,
    reasoning: string
  ): { text: string; reasoning: string } => {
    if (thinkLeakResolved) return { text, reasoning };
    // Scan only what has arrived since the last flush, overlapping by
    // `THINK_CLOSE.length - 1` so a marker split across two flushes is still
    // seen whole.
    // Defensive: if the text is shorter than what we have already scanned it
    // is a different (or restarted) message, so the cursor is meaningless.
    if (text.length < thinkLeakScanned) thinkLeakScanned = 0;
    const from = Math.max(0, thinkLeakScanned - (THINK_CLOSE.length - 1));
    const present = text.indexOf(THINK_CLOSE, from) !== -1;
    thinkLeakScanned = text.length;
    if (!present) return { text, reasoning };
    // Marker is there: now do the real (full-text) split, which needs the
    // whole string to find the matching `<think>` and cut at the right place.
    const split = splitLeakedThinkTag(text);
    if (!split) return { text, reasoning };
    thinkLeakResolved = true;
    return {
      text: split.text,
      reasoning: reasoning ? `${reasoning}\n${split.reasoning}` : split.reasoning,
    };
  };

  // Some OpenAI-compatible endpoints (observed with a custom local server)
  // re-emit the *entire* completion as one final `agent_message_chunk` after
  // having already streamed it token-by-token, instead of a genuine
  // incremental delta — goosed forwards whatever chunk it gets, so without
  // this guard the message ends up with its own full text duplicated back to
  // back. A real incremental chunk is never byte-identical to everything
  // already accumulated, so this only ever catches that echo (guarded by a
  // length floor so a short, coincidentally-repeated delta can't trip it).
  const ECHO_GUARD_MIN_LEN = 24;
  const dropEchoedChunk = (soFar: string, incoming: string) =>
    incoming.length >= ECHO_GUARD_MIN_LEN && incoming === soFar ? '' : incoming;

  const flushDeltas = () => {
    if (flushHandle != null) {
      cancelAnimationFrame(flushHandle);
      flushHandle = null;
    }
    if (!pendingText && !pendingReasoning) return;
    const t = pendingText;
    const r = pendingReasoning;
    pendingText = '';
    pendingReasoning = '';
    set((s) => {
      const msgs = s.messages.slice();
      const last = msgs[msgs.length - 1];
      if (
        last &&
        last.role === 'assistant' &&
        (last.open || isStragglerAssistantMessage(last, s.busy))
      ) {
        const added = dropEchoedChunk(last.text, t);
        // Reasoning after text is a new step, like a tool call. Text that is
        // only white space so far leaves the pause standing.
        const paused = last.textPaused || (!!r.trim() && !!last.text.trim());
        const fixed = resolveThinkLeak(
          paused && added.trim() ? resumeText(last.text, added) : last.text + added,
          last.reasoning + dropEchoedChunk(last.reasoning, r)
        );
        msgs[msgs.length - 1] = {
          ...last,
          ...fixed,
          textPaused: paused && !added.trim(),
        };
        return { messages: msgs };
      }
      // A new assistant message starts here, so the leaked-tag scan cursor has
      // to go back to zero — it indexes into *this* message's text, and
      // `discardDeltas` (the other reset point) does not run on this path.
      // `thinkLeakResolved` is deliberately left alone: it was already
      // per-stream rather than per-message before this change, and widening it
      // here would alter behaviour rather than just cost.
      thinkLeakScanned = 0;
      const fixed = resolveThinkLeak(t, r);
      const closed = closeOpen(msgs);
      closed.push({
        id: newId(),
        role: 'assistant',
        ...fixed,
        toolCalls: [],
        streaming: true,
        open: true,
      });
      return { messages: closed };
    });

    // Runaway-generation guard (see `hasRepetitionLoop`'s doc comment) —
    // checked on every flush, not every raw token, so it stays cheap. Gated on
    // `!s.replaying`, not just `s.busy`: `loadSession` sets `busy: true` for
    // the whole `session/load` replay too (it's the same event pipeline as a
    // live turn), so a long-but-legitimate historical message — reconstructed
    // in a handful of rapid flush bursts rather than gradually over real
    // time — could otherwise trip this heuristic purely from replaying old,
    // already-fine history (confirmed real report: loading a long past chat
    // surfaced this suggestion with nothing actually running). This only
    // *suggests* cancelling (via `loopSuspected`) — it never cancels on its
    // own; the model may yet recover, and the choice is the user's.
    const s = get();
    // Throttled to ~2Hz rather than run on every rAF flush: `hasRepetitionLoop`
    // is a nested `indexOf` sweep over a 4000-char window, and a degenerate
    // loop takes many seconds to establish itself — detecting it within half a
    // second of the frame that would have caught it is indistinguishable to the
    // user, since this only *suggests* cancelling and never acts on its own.
    const nowMs = Date.now();
    const loopCheckDue = nowMs - lastLoopCheck >= LOOP_CHECK_INTERVAL_MS;
    if (!s.loopSuspected && loopCheckDue) {
      lastLoopCheck = nowMs;
      const last = s.messages[s.messages.length - 1];
      // Slice BEFORE joining: hasRepetitionLoop only inspects a trailing
      // window (4000 chars by default) of whatever it's handed, so joining
      // the entire (potentially 50–200KB) reasoning+text on every rAF flush
      // just to discard all but the tail was per-frame megabyte-scale string
      // churn. The +1 keeps the '\n' join marker inside the preserved span,
      // so the checked window is byte-identical to joining first.
      const LOOP_CHECK_WINDOW = 4000;
      if (
        s.busy &&
        !s.replaying &&
        last?.role === 'assistant' &&
        last.open &&
        hasRepetitionLoop(
          last.reasoning.slice(-LOOP_CHECK_WINDOW - 1) + '\n' + last.text.slice(-LOOP_CHECK_WINDOW)
        )
      ) {
        set({ loopSuspected: true });
      }
    }
  };

  const bufferDelta = (field: 'text' | 'reasoning', text: string) => {
    // Within one flush the reasoning comes before the text, so text already
    // waiting goes out first.
    if (field === 'reasoning' && pendingText) flushDeltas();
    if (field === 'text') pendingText += text;
    else pendingReasoning += text;
    if (flushHandle == null) flushHandle = requestAnimationFrame(flushDeltas);
  };

  const discardDeltas = () => {
    if (flushHandle != null) {
      cancelAnimationFrame(flushHandle);
      flushHandle = null;
    }
    pendingText = '';
    pendingReasoning = '';
    thinkLeakResolved = false;
    thinkLeakScanned = 0;
    lastLoopCheck = 0;
  };

  // The actual turn-submission body, behind `send()`.
  // Callers MUST have already acquired the `sendInFlight` guard — this core
  // deliberately does not re-check it (a caller holds the guard across its
  // whole prepare-then-send sequence and then delegates here). Returns whether
  // the prompt was actually handed to the backend (the caller's guard-abort
  // rollback depends on it: if we aborted before submission, side effects like
  // a caller's already-applied side effects should be undone; if we submitted, don't).
  //
  // `snapshot` lets a caller that runs its own ensureSession() first
  // hand over the composer state a caller captured BEFORE that
  // call — newSession()'s optimistic clear wipes droppedFiles/attachments/
  // pendingImages, so reading them only after a lazy session-create would
  // silently drop the first message's files.
  // The watch latch `loadSession` applies: set only while `spectateSession`
  // is loading, so any other load clears a stale one.
  let spectatePending: string | null = null;

  // The untrusted-provider notice, from any attach path.
  const warnIfUntrusted = (what: string) => {
    const warning = untrustedWarning(what, get());
    if (warning) set({ warning });
  };

  /** Remember what `outputs` holds as a turn starts, so that when it ends the
      new and changed entries can be told apart (`finishTurnOutputs`). The
      snapshot is recursive, so an edit to a file anywhere under `outputs` —
      even nested in a subfolder, even within the same second — counts. */
  const beginTurnOutputs = async (sessionId: string): Promise<void> => {
    turnOutputs = null;
    const cwd = get().cwd;
    if (!cwd) return;
    turnOutputs = { sessionId, cwd, before: await snapshotOutputs(cwd) };
  };

  /** A turn ended (completed or failed): snapshot `outputs` again, hand the
      drawer a fresh top-level listing, and put a card for every new or changed
      top-level entry on the turn's last answer. Flags the drawer's button when
      anything changed. Does nothing if the window has moved to another chat
      meanwhile — the guard runs before any shared state is touched, so a late
      completion can't clobber the chat the user moved on to. */
  const finishTurnOutputs = async (sessionId: string): Promise<void> => {
    const turn = turnOutputs;
    if (!turn || turn.sessionId !== sessionId) return;
    turnOutputs = null;
    const [afterListing, afterSnapshot] = await Promise.all([
      listOutputs(turn.cwd),
      snapshotOutputs(turn.cwd),
    ]);
    if (get().sessionId !== sessionId || get().cwd !== turn.cwd) return;
    useArtifactsStore.getState().setListing(turn.cwd, afterListing);
    const changed = changedEntries(turn.before, afterSnapshot);
    if (changed.length === 0) return;
    // Something changed: flag the drawer whether or not a card can be attached
    // to the last message (a turn that errored before any answer still counts).
    useArtifactsStore.getState().markNew();
    const refs: OutputRef[] = changed.map(toOutputRef);
    set((s) => {
      const i = s.messages.length - 1;
      if (i < 0 || s.messages[i].role !== 'assistant') return s;
      const msgs = s.messages.slice();
      msgs[i] = { ...msgs[i], outputs: refs, outputsCwd: turn.cwd };
      return { messages: msgs };
    });
  };

  /** Start a cartridge run in the chat: the request shows at once, the run's
      card follows it, and the deliverable arrives when the chat reloads at
      the end (`CartridgeRunCard`). No turn is in flight meanwhile. */
  const startCartridge = async (
    sessionId: string,
    command: string,
    text: string,
    attachments: Attachment[],
    files: PathInfo[]
  ): Promise<boolean> => {
    if (files.some((f) => f.is_dir)) {
      set({ error: `/${command} reads files, not folders. Attach the files themselves.` });
      return false;
    }
    if (files.some((f) => isImageFileName(f.name)) || get().pendingImages.length) {
      set({ error: `/${command} reads text, so it can’t take an image.` });
      return false;
    }
    const userMsg: Message = {
      id: newId(),
      role: 'user',
      text: text ? `/${command} ${text}` : `/${command}`,
      reasoning: '',
      toolCalls: [],
      streaming: false,
      open: false,
      attachedFiles: [
        ...files.map((f) => ({ name: f.name, kind: 'file' as const })),
        ...attachments.map((a) => ({ name: a.label, kind: 'document' as const })),
      ],
    };
    if (!userMsg.attachedFiles?.length) userMsg.attachedFiles = undefined;
    set((s) => ({
      messages: [...s.messages, userMsg],
      droppedFiles: [],
      attachments: [],
      error: null,
      errorType: null,
    }));
    try {
      await useCartridgeStore.getState().start(sessionId, {
        command,
        text,
        documents: attachments.map((a) => ({
          label: a.label,
          content: a.content,
          pinned: a.pinned ?? false,
        })),
        attached_paths: files.map((f) => f.path),
      });
      return true;
    } catch (e) {
      // Nothing was stored: take the request back out and hand the
      // attachments back to the composer.
      set((s) => ({
        messages: s.messages.filter((m) => m.id !== userMsg.id),
        droppedFiles: s.sessionId === sessionId ? files : s.droppedFiles,
        attachments: s.sessionId === sessionId ? attachments : s.attachments,
        error: String(e),
      }));
      return false;
    }
  };

  const doSend = async (
    text: string,
    snapshot?: {
      droppedFiles: PathInfo[];
      attachments: Attachment[];
      pendingImages: PendingImage[];
    },
    debate = false,
    /** A cartridge command: the engine runs it instead of a turn. */
    cartridge?: string,
    /** `/tidy`: Kitty grades the chats and this turn proposes a tidy. */
    tidy = false,
    /** `/schedule`: this turn proposes a scheduled task. */
    schedule = false,
    /** `/ssh`: this chat works on the server the request names. */
    ssh = false
  ): Promise<boolean> => {
    const trimmed = text;
    // Captured before ANY await — see the note above. This is also what makes
    // a plain send() on a blank chat keep its dropped files: ensureSession()
    // → newSession() clears these very fields optimistically below.
    const attachments = snapshot?.attachments ?? get().attachments;
    const pendingImages = snapshot?.pendingImages ?? get().pendingImages;
    const files = snapshot?.droppedFiles ?? get().droppedFiles;
    let submitted = false;
    try {
      let sessionId: string;
      try {
        sessionId = await get().ensureSession();
      } catch (e) {
        // Real, observed bug: an uncaught failure here (e.g. goosed down)
        // used to throw out of send() with no user-facing error and, on a
        // concurrent/overlapping call, could leave `busy` stuck true —
        // reset it explicitly and surface the error instead.
        set({ busy: false, error: String(e) });
        return false;
      }
      // Session-identity re-check across the creation await: a New Chat /
      // session switch that landed while ensureSession() was in flight must
      // not have this prompt prepared (and later sent) against the session
      // it was started for — abort cleanly instead.
      if (get().sessionId !== sessionId) return false;
      if (cartridge) return await startCartridge(sessionId, cartridge, trimmed, attachments, files);

      // Agentic-mode images go as native ACP image content blocks instead of a
      // bare filesystem path reference (Round-3 item 17 — fixes untrusted/remote
      // providers failing with "file not found": the model no longer has to
      // correctly invoke a file tool on an exact path just to see the picture).
      // `files` (droppedFiles) is only ever populated in agentic mode —
      // chat-only mode's `addDroppedPaths` routes every drop straight through
      // `inlineFileAsAttachment` instead (which now sends chat-mode image
      // drops through the exact same native-image-block mechanism, just via
      // `pendingImages` below rather than this `droppedFiles`-derived list).
      const imageFiles = files.filter((f) => !f.is_dir && isImageFileName(f.name));
      const imageSet = new Set(imageFiles);
      const otherFiles = files.filter((f) => !imageSet.has(f));
      let images: { mime: string; data_url: string }[] | undefined;
      if (imageFiles.length) {
        const results = await Promise.all(
          imageFiles.map(async (f) => {
            try {
              const file = await ipc.readFileAny(f.path);
              return { mime: file.mime ?? 'image/png', data_url: file.content };
            } catch (e) {
              set({ error: String(e) });
              return null;
            }
          })
        );
        images = results.filter((r): r is { mime: string; data_url: string } => r !== null);
      }
      // Clipboard-attached images (Round-4) go through regardless of mode —
      // unlike the droppedFiles-based extraction above, which is specifically
      // about file *drops* and stays agentic-only.
      if (pendingImages.length) {
        images = [
          ...(images ?? []),
          ...pendingImages.map((p) => ({ mime: p.mime, data_url: p.data_url })),
        ];
      }

      // Inlined content and path references are no longer mutually exclusive.
      // Which one a drop produced is decided per-provider in
      // `addDroppedPaths`, and a pasted document can add an attachment to a
      // turn that also carries dropped paths — so both blocks are emitted when
      // both exist, rather than the attachment branch shadowing the paths.
      // Absolute paths of non-image attachments. Sent alongside the turn so the
      // daemon adds them to the session's approval-free read set — the model can
      // then open an attached file directly instead of hitting a sandbox
      // approval for a path outside its workspace (images go inline, not by
      // path, so they're excluded here). The backend lays these and the
      // inlined documents out around the typed text (`turn_text::compose`).
      const attachedPaths = otherFiles.length ? otherFiles.map((f) => f.path) : undefined;
      const documents = attachments.length
        ? attachments.map((a) => ({
            label: a.label,
            content: a.content,
            pinned: a.pinned ?? false,
          }))
        : undefined;

      // Snapshot what's attached to this turn before the set() below clears
      // droppedFiles/attachments/pendingImages from composer state — otherwise
      // there'd be no record of it on the sent message at all (Round-7 fix).
      const attachedFiles: {
        name: string;
        kind: 'file' | 'document' | 'image' | 'debate';
      }[] = [
        ...otherFiles.map((f) => ({ name: f.name, kind: 'file' as const })),
        ...imageFiles.map((f) => ({ name: f.name, kind: 'image' as const })),
        ...attachments.map((a) => ({ name: a.label, kind: 'document' as const })),
        ...pendingImages.map((_p, i) => ({
          name: pendingImages.length > 1 ? `Clipboard image ${i + 1}` : 'Clipboard image',
          kind: 'image' as const,
        })),
        ...(debate ? [{ name: 'Debate brief', kind: 'debate' as const }] : []),
        ...(tidy ? [{ name: 'Tidy candidates', kind: 'document' as const }] : []),
        ...(schedule ? [{ name: 'Scheduling instructions', kind: 'document' as const }] : []),
        ...(ssh ? [{ name: 'Server instructions', kind: 'document' as const }] : []),
      ];

      const userMsg: Message = {
        id: newId(),
        role: 'user',
        text:
          trimmed ||
          (debate ? '/debate' : '') ||
          (attachments.length
            ? `(${attachments.length} document(s))`
            : pendingImages.length
              ? `(${pendingImages.length} image(s))`
              : ''),
        reasoning: '',
        toolCalls: [],
        streaming: false,
        open: false,
        attachedFiles: attachedFiles.length ? attachedFiles : undefined,
      };
      // Second identity re-check, covering the image-read / persona-override
      // awaits above: committing the user bubble + `busy: true` here after a
      // New Chat landed mid-preparation would append to the NEW session's
      // blank list and leave its busy flag stuck on a turn whose events all
      // belong to the abandoned session. Aborting means the typed text is
      // lost — the lesser evil, and the user explicitly moved on.
      await beginTurnOutputs(sessionId);
      if (get().sessionId !== sessionId) return false;
      // Fresh turn: clear any leftover stop/abandon state so its events flow
      // and a prior force-stop on this session no longer suppresses them.
      clearStopGrace();
      discardDeltas();
      set((s) => ({
        messages: [...s.messages, userMsg],
        droppedFiles: [],
        attachments: [],
        pendingImages: [],
        busy: true,
        error: null,
        errorType: null,
        // Optimistic clear: a stale "can't reach the provider" banner from a
        // previous failure should not persist across a fresh send attempt —
        // this is the actual fix for the "stuck until restart" bug, since
        // this was the only field of its kind with no self-clearing path at
        // all. If this attempt also fails, onChatError/emit_health_from_send_result
        // will set it again.
        providerOffline: false,
        stopPhase: null,
        abandonedSession: null,
        loopSuspected: false,
        subagents: resetSubagents(),
      }));
      lastSentAt = performance.now();
      lastSentProvider = get().providerName;
      lastSentModel = get().model;
      submitted = true;
      await ipc.sendPrompt(
        sessionId,
        trimmed,
        images,
        attachedPaths,
        documents,
        debate,
        tidy,
        schedule,
        ssh
      );
      // A turn that carried attachments just widened the session's grant set
      // daemon-side. Re-read it now, before the model's first tool call, or
      // the approval check still judges those files against chat_dir/cwd
      // alone and prompts for a file the user just handed over.
      if (attachedPaths?.length) void get().refreshSessionGrants();
      return submitted;
    } catch (e) {
      set({ busy: false, error: String(e) });
      return false;
    }
  };

  return {
    sessionId: null,
    cwd: null,
    isDefaultFolder: true,
    sessionEpoch: 0,
    backgroundSession: null,
    backgroundTurnToast: null,
    chatDir: null,
    sessionGrants: null,
    title: null,
    thinkingEffort: null,
    creatingSession: false,
    messages: [],
    droppedFiles: [],
    attachments: [],
    pendingImages: [],
    pendingAttachments: [],
    busy: false,
    sessionProviderId: null,
    sessionModelId: null,
    sessionConcluded: false,
    concludedReason: null,
    replaying: false,
    error: null,
    errorType: null,
    providerTier: null,
    providerHost: null,
    providerOffline: false,
    checkingConnection: false,
    isTrusted: false,
    model: null,
    providerName: null,
    providerSupportsVision: false,
    providerAcceptsImages: null,
    providerHasTools: true,
    warning: null,
    compactionNotice: null,
    stopPhase: null,
    abandonedSession: null,
    loopSuspected: false,
    subagents: resetSubagents(),
    // Set once by `spectateSession` (and cleared by `exitSpectate` on Android).
    spectating: null,
    spectateReturn: null,

    dismissWarning: () => set({ warning: null }),
    dismissCompactionNotice: () => set({ compactionNotice: null }),
    dismissBackgroundToast: () => set({ backgroundTurnToast: null }),

    compact: async () => {
      const sid = get().sessionId;
      if (!sid) return;
      try {
        const r = await ipc.compactSession(sid);
        // The engine starts its own pass after an overflow. If it is still
        // running, say so (its `chat://compaction` reopens the chat); if it
        // already folded everything, there is nothing left to do here and the
        // chat must reopen rather than stay blocked.
        const reopen = r.compacted || r.skip === 'nothing_to_fold' || r.skip === 'below_threshold';
        if (r.skip === 'lock_held') {
          set({
            compactionNotice:
              'This chat is being compacted now. It will reopen as soon as that finishes.',
          });
          return;
        }
        set((s) => ({
          // The daemon distinguishes its skip reasons now (summarizer
          // unreachable, lock held, nothing old enough, storage failure);
          // show the one it gave rather than assuming the benign case. A
          // session stuck at the context limit and a healthy no-op used to
          // produce the identical sentence, which is precisely the pair a
          // user needs told apart.
          compactionNotice: r.compacted
            ? `Context manually compacted: ${r.messages_compacted ?? 0} older turns folded (${r.tokens_before ?? 0} → ${r.tokens_after ?? 0} tokens).`
            : (r.reason ?? 'Nothing old enough to compact yet.'),
          // A session concluded *because* it overflowed is exactly the one a
          // successful compaction makes usable again — the room the error was
          // about now exists. Compacting for any other reason must not
          // silently reopen a session concluded on some other ground, so this
          // is keyed on the reason, not on `sessionConcluded` alone.
          sessionConcluded:
            reopen && s.concludedReason === 'context_exceeded' ? false : s.sessionConcluded,
          concludedReason:
            reopen && s.concludedReason === 'context_exceeded' ? null : s.concludedReason,
        }));
      } catch (e) {
        set({
          compactionNotice: `Compact failed — ${String(e)}`,
        });
      }
    },

    refreshProvider: async (prefetched?: ProviderView[]) => {
      try {
        const providers = prefetched ?? (await ipc.listProviders());
        // `provider://activated` is a broadcast (every open window's store
        // calls this on any window's switch), and `p.active` is a single
        // global flag — deriving "this window's provider" from it directly
        // was the cross-window bleed bug (window A's badge/model flipped
        // whenever window B switched providers). A window with a live
        // session has its own per-session stamp (sessionProviderId, set by
        // loadSession from the session's own metadata and kept current by
        // activateProvider's session-scoped PATCH) — resolve against that
        // first, falling back to the global flag only pre-session, which is
        // exactly when the switcher is unlocked and this global default is
        // what a brand-new session will actually start on.
        const cur0 = get();
        const active =
          cur0.sessionId !== null && cur0.sessionProviderId
            ? (providers.find((p) => p.id === cur0.sessionProviderId) ??
              providers.find((p) => p.active))
            : providers.find((p) => p.active);
        // Defensive parse: a provider with a blank/unparseable `base_url`
        // (the local provider ships `''`) made `new URL` throw here, dropping
        // the ENTIRE derivation into the failure shape below (model: null,
        // providerHasTools: true, providerSupportsVision: false) even though
        // `listProviders` succeeded — one malformed field must only cost its
        // own value, not the rest.
        let activeHost: string | null = null;
        if (active) {
          try {
            activeHost = new URL(active.base_url).host;
          } catch {
            activeHost = null;
          }
        }
        set({
          providerTier: active ? active.network_tier : null,
          providerHost: active ? activeHost : null,
          isTrusted: active ? active.is_trusted : false,
          // The session's OWN model, not the provider's first: a profile lists
          // several, and a session pinned to any but the first was labelled
          // with a model it was not using. A delegate watched from the
          // specialist chip is the sharpest case — its host is chosen for it,
          // and is rarely the head of the list.
          model: cur0.sessionModelId ?? active?.models[0] ?? null,
          providerName: active ? active.info?.provider_name || active.provider_type : null,
          providerSupportsVision: active ? active.supports_vision : false,
          providerAcceptsImages: active ? active.accepts_images : null,
          providerHasTools: active ? active.tools_supported : true,
        });
        const cur = get();
        if (active && cur.sessionId === null && !cur.creatingSession) {
          // A window with no chat yet (a fresh window, before its first
          // message): show the picker for the card its first chat will use,
          // as the badge already does. Picking a level creates the chat
          // (`setThinkingEffort`).
          try {
            const thinkingEffort = await ipc.getCardEffort(active.id);
            if (get().sessionId === null) set({ thinkingEffort });
          } catch {
            // keep whatever's showing
          }
        } else if (active && cur.sessionId !== null) {
          // A live session: its card or model may have just changed, so
          // re-derive the effort control — against the chat's own card,
          // which the backend resolves — so the picker appears/disappears/
          // re-scopes without a reload. Best-effort: a failure leaves the
          // current value alone.
          try {
            const thinkingEffort = await ipc.getThinkingEffort(cur.sessionId);
            set({ thinkingEffort });
          } catch {
            // keep whatever's showing
          }
        }
      } catch {
        set({
          providerTier: null,
          providerHost: null,
          // A stale `true` here would mislead `addDroppedPaths` into skipping
          // the untrusted-provider file warning after a failed refresh — reset
          // it alongside the rest of the derived provider state.
          isTrusted: false,
          model: null,
          providerName: null,
          providerSupportsVision: false,
          providerAcceptsImages: null,
          providerHasTools: true,
        });
      }
    },

    spectateSession: async (sessionId, specialist, providerId, modelId) => {
      // On Android, spectating runs inside the single hub window, so remember
      // the parent chat the user can return to. Preserve any outer return target
      // if switching between workers mid-spectate.
      if (isAndroid() && !get().spectating) {
        const cur = get();
        if (cur.sessionId) {
          set({
            spectateReturn: {
              sessionId: cur.sessionId,
              cwd: cur.cwd ?? '',
              title: cur.title,
              providerId: cur.sessionProviderId,
              modelId: cur.sessionModelId,
            },
          });
        }
      }
      // Latch *before* the load: `loadSession` replays the transcript through
      // the same events a live turn uses, and a composer that is briefly
      // enabled during a multi-second replay is a composer someone can type
      // into. The latch is also what stops `loadSession` writing this
      // provider/model back to the delegate's session — see its
      // `setSessionProvider` call.
      set({ spectating: specialist });
      spectatePending = specialist;
      // The delegate's own host, from the `subagent-status` event. Passed so
      // the header badge names the model that is actually doing the work;
      // without it `refreshProvider` falls back to the globally active profile
      // and labels the window with the MAIN model.
      try {
        await get().loadSession(sessionId, '', undefined, providerId, modelId);
      } finally {
        spectatePending = null;
      }
      // Then follow it live (#56): the delegate is running in the engine, not
      // from this window, so nothing else would stream it here.
      try {
        const live = await ipc.attachSessionStream(sessionId);
        if (live && get().sessionId === sessionId) set({ busy: true });
      } catch (e) {
        console.warn('attachSessionStream failed', e);
      }
    },
    exitSpectate: async () => {
      const target = get().spectateReturn;
      set({ spectateReturn: null });
      if (!target) return;
      await get().loadSession(
        target.sessionId,
        target.cwd,
        target.title ?? undefined,
        target.providerId ?? undefined,
        target.modelId ?? undefined
      );
    },
    adoptSession: async (info) => {
      // Replay the handed-off conversation (Expand / auto-promote) so the full
      // window shows it — previously this only set the session id, leaving the
      // window blank until the next streamed token. loadSession does the replay
      // plus mode/provider/approval setup; goosed is the source of truth.
      await get().loadSession(info.session_id, info.cwd);
      // If handed off mid-turn, overwrite whatever the replay produced with
      // the overlay's own accurate render-state snapshot — session/load's
      // replay doesn't reliably include an in-progress turn's not-yet-
      // committed partial content (confirmed real report: some of the
      // response being generated didn't transfer on Expand). The snapshot's
      // last message already carries the correct `open`/`streaming` state, so
      // further live deltas for this session (still arriving, since goosed
      // keeps generating) append to it normally instead of spawning a
      // duplicate.
      //
      // Gate on session IDENTITY, not the epoch: loadSession itself bumps
      // `sessionEpoch`, so an epoch captured before it can never match after
      // it — the snapshot was silently never applied. A New Chat / session
      // switch that landed during the replay await still skips the snapshot,
      // because it leaves this window bound to a different (or no) session.
      if (info.messages && get().sessionId === info.session_id) {
        set({ messages: info.messages });
      }
    },

    adoptOverlayRun: async (info) => {
      get().bindEvents();
      clearStopGrace();
      discardDeltas();
      overlayDrainTarget = info.session_id;
      overlayDrainQueue = [];
      const epoch = get().sessionEpoch + 1;
      set({
        sessionId: info.session_id,
        sessionEpoch: epoch,
        spectating: null,
        replaying: false,
        cwd: info.cwd,
        chatDir: info.cwd,
        isDefaultFolder: info.is_default_folder ?? true,
        thinkingEffort: info.thinking_effort ?? null,
        creatingSession: false,
        title: null,
        messages: [],
        droppedFiles: [],
        attachments: [],
        pendingImages: [],
        pendingAttachments: [],
        busy: true,
        sessionProviderId: info.provider_id ?? null,
        sessionModelId: info.model_id ?? null,
        sessionConcluded: false,
        concludedReason: null,
        error: null,
        errorType: null,
        providerOffline: false,
        warning: null,
        compactionNotice: null,
        stopPhase: null,
        abandonedSession: null,
        loopSuspected: false,
        subagents: resetSubagents(),
        backgroundSession: null,
        backgroundTurnToast: null,
      });
      void ipc.bindWindowSession(info.session_id).catch(() => {});
      void get().refreshSessionGrants();
      void get().refreshProvider();
      try {
        const drained = await ipc.drainOverlayRun(info.session_id);
        if (get().sessionId !== info.session_id || get().sessionEpoch !== epoch) {
          if (overlayDrainTarget === info.session_id) {
            overlayDrainTarget = null;
            overlayDrainQueue = [];
          }
          return;
        }
        const queued = overlayDrainQueue;
        overlayDrainTarget = null;
        overlayDrainQueue = [];
        if (drained.events.length === 0 && queued.length === 0) {
          // Safety fallback: if the backend buffer expired before the window
          // mounted, replay the persisted session from the engine rather than
          // leaving a blank chat.
          await get().loadSession(info.session_id, info.cwd);
          void useApprovalStore.getState().refresh();
          return;
        }
        runBatched(() => {
          const combined = [...drained.events, ...queued];
          for (const { event, payload } of combined) {
            replayHandlers.get(event)?.(payload as never);
          }
          flushDeltas();
          if (!drained.busy && get().busy) {
            set((s) => ({ busy: false, messages: closeOpen(s.messages) }));
          }
        });
        void useApprovalStore.getState().refresh();
      } catch (e) {
        if (overlayDrainTarget === info.session_id) {
          overlayDrainTarget = null;
          overlayDrainQueue = [];
        }
        if (get().sessionId === info.session_id && get().sessionEpoch === epoch) {
          set({ busy: false, error: String(e) });
        }
      }
    },

    handOffToMain: async () => {
      const s = get();
      // Feature 5: Expand always opens a brand-new chat window (never
      // re-targets an already-open one) — the handoff snapshot travels as a
      // direct argument to that new window's creation, keyed by its own
      // label server-side, rather than through the older global
      // `active_session` slot (`setActiveSession`/`session://active`), which
      // remains in place only for the unrelated provider context-handoff
      // gate and would otherwise race every open chat window into adopting
      // the same handoff.
      const handoff = s.sessionId
        ? {
            session_id: s.sessionId,
            cwd: s.cwd ?? '',
            thinking_effort: s.thinkingEffort,
            is_default_folder: s.isDefaultFolder,
            // Carried so the new window adopts this chat's pinned provider
            // rather than resolving the global default for itself.
            provider_id: s.sessionProviderId,
            model_id: s.sessionModelId,
            // Snapshot of live render state, for adoptSession() to apply after
            // its replay — see that action's own comment for why this is
            // needed (session/load's replay alone can drop an in-progress
            // turn's partial content). Only while a turn is running: an idle
            // chat's replay is complete, and shipping the whole transcript
            // through IPC twice bought nothing.
            ...(s.busy ? { messages: s.messages } : {}),
          }
        : null;
      // A rejected window-open/hide pair used to escape as an unhandled
      // rejection and leave the overlay showing the just-handed-off session
      // with a dead Stop button — surface it instead and keep local state
      // (the handoff didn't happen, so nothing here should reset).
      try {
        await ipc.openNewChatWindow(handoff);
        await ipc.hideOverlay();
      } catch (e) {
        set({ error: String(e) });
        return;
      }
      // No new goosed session is created here — ensureSession() lazily makes
      // one the next time this (now-blank) overlay actually sends a message.
      clearStopGrace();
      discardDeltas();
      set({
        sessionId: null,
        // Bump the epoch like every other session-changing action: an
        // in-flight loadSession replay for the handed-off session must not
        // land its completion set on this now-blank overlay.
        sessionEpoch: get().sessionEpoch + 1,
        cwd: null,
        chatDir: null,
        sessionGrants: null,
        title: null,
        thinkingEffort: null,
        isDefaultFolder: true,
        sessionProviderId: null,
        sessionModelId: null,
        sessionConcluded: false,
        concludedReason: null,
        replaying: false,
        messages: [],
        droppedFiles: [],
        attachments: [],
        pendingImages: [],
        pendingAttachments: [],
        // Any backgrounded-turn indicator/toast that predates this handoff
        // belongs to a session this blank overlay no longer displays — clear
        // them so the stale "still running" indicator / completion toast can't
        // linger on a blank chat.
        backgroundSession: null,
        backgroundTurnToast: null,
        error: null,
        errorType: null,
        providerOffline: false,
        busy: false,
        warning: null,
        compactionNotice: null,
        stopPhase: null,
        abandonedSession: null,
        loopSuspected: false,
        subagents: resetSubagents(),
      });
    },

    retryConnection: async () => {
      const providerId = get().sessionProviderId;
      set({ checkingConnection: true });
      try {
        // This chat's own card, not the global default (#9).
        if (providerId) await ipc.testProviderConnection(providerId);
        else await ipc.testActiveProviderConnection();
        // A check the user asked for and that passed — same reasoning as the
        // health-tick handler: retire the "can't reach provider" card too,
        // not just the banner, or the retry appears to have done nothing.
        set((s) => ({
          providerOffline: false,
          ...(isConnectivityError(s.error, s.errorType) ? { error: null, errorType: null } : null),
        }));
      } catch (e) {
        set({ providerOffline: true, error: String(e) });
      } finally {
        set({ checkingConnection: false });
      }
    },

    newSession: async (cwd?: string) => {
      // WS8: if a turn is in flight for the session this window is leaving,
      // keep it running in the background (approved design) — remember it so
      // its completion surfaces as a toast with a "jump back" action, and a
      // subtle "still running" indicator shows meanwhile.
      const leaving = get();
      if (leaving.busy && leaving.sessionId) {
        set({
          backgroundSession: {
            sessionId: leaving.sessionId,
            cwd: leaving.cwd ?? '',
            title: leaving.title,
          },
        });
      }
      // Bump the session epoch up front — any in-flight `loadSession` replay
      // (which captured the previous epoch) will see the mismatch in its
      // finally and skip applying its stale replay state to this new chat.
      const epoch = get().sessionEpoch + 1;
      // Optimistic clear (owner: New Chat should manifest instantly, not only
      // once the ACP round trip(s) finish) — the blank chat shows immediately;
      // `sessionId: null` here is safe against a concurrent send() racing in
      // (it would call ensureSession() → newSession() again, but
      // getOrCreateSession dedupes the actual IPC call below).
      //
      // `thinkingEffort` is deliberately left as-is here (NOT nulled) — a
      // fresh session on the same provider/model will almost always have the
      // same value, so carrying the outgoing session's forward avoids
      // `EffortPicker` visibly popping in late relative to `ProviderBadge`.
      // `creatingSession` gates interactivity on it instead, so a click during
      // the gap can't act on a session id that doesn't exist yet. The real
      // `session/new` response below is still the sole source of truth and
      // overwrites it the moment it lands.
      clearStopGrace();
      discardDeltas();
      set({
        sessionId: null,
        sessionEpoch: epoch,
        // A watch window that starts a chat of its own stops watching.
        spectating: null,
        spectateReturn: null,
        // A fresh blank chat is never "replaying" — leaving the stale value
        // would pin the "Loading conversation…" placeholder on it forever,
        // since the epoch guard now stops the old replay from clearing it.
        replaying: false,
        cwd: null,
        chatDir: null,
        sessionGrants: null,
        // Blank-chat default until the real `session/new` response lands with
        // the actual value — leaving the outgoing session's folder pill on a
        // fresh chat would show (and offer a no-op reset for) a folder this
        // new session never had.
        isDefaultFolder: true,
        creatingSession: true,
        title: null,
        messages: [],
        droppedFiles: [],
        attachments: [],
        pendingImages: [],
        // pendingAttachments intentionally NOT cleared here: ensureSession()
        // calls newSession() mid-flight while a drop's own addDroppedPaths
        // is still copying a file into the not-yet-created session's folder
        // (see inlineFileAsAttachment's ensureSession() call) — clearing it
        // here flash-hid that in-flight chip. addDroppedPaths's own `finally`
        // already removes exactly the paths it added once that flow settles,
        // so nothing can linger.
        error: null,
        errorType: null,
        providerOffline: false,
        busy: false,
        sessionProviderId: null,
        sessionModelId: null,
        sessionConcluded: false,
        concludedReason: null,
        warning: null,
        compactionNotice: null,
        stopPhase: null,
        abandonedSession: null,
        loopSuspected: false,
        subagents: resetSubagents(),
      });
      try {
        let info: SessionInfo;
        try {
          info = await getOrCreateSession(cwd);
        } catch (e) {
          // Suppress the transient "resource not found" goosed throws when
          // New Chat lands immediately after deleting the chat that was
          // active — silently retry once rather than showing the user an
          // error for a race that isn't actually their new session's fault.
          if (Date.now() - recentOwnSessionDeleteAt > OWN_DELETE_RETRY_WINDOW_MS) throw e;
          recentOwnSessionDeleteAt = 0;
          info = await getOrCreateSession(cwd);
        }
        recentOwnSessionDeleteAt = 0;
        // Epoch re-check: a loadSession (or a second New Chat) that started
        // while this create was in flight bumped the epoch — applying this
        // late-arriving result would clobber that newer session's id/cwd/mode
        // while leaving its messages in place. `creatingSession` is still
        // ours to clear either way: nobody else resets it, and a stale skip
        // would otherwise pin the composer in its non-interactive state.
        if (epoch !== get().sessionEpoch) {
          set({ creatingSession: false });
          return;
        }
        set({
          sessionId: info.session_id,
          cwd: info.cwd,
          isDefaultFolder: info.is_default_folder,
          chatDir: info.cwd,
          thinkingEffort: info.thinking_effort,
          // Adopt the pin the backend stamped onto this session. Without it
          // `sessionProviderId` stayed null for every chat started in this
          // window, and `refreshProvider` below resolved from the global
          // `active` flag instead — so changing the default provider in
          // Settings re-pointed the model, badge, vision gate and system
          // prompt of chats that were already open. `loadSession` has always
          // done this from `_meta`; creation never did.
          sessionProviderId: info.provider_id,
          sessionModelId: info.model_id,
          creatingSession: false,
        });
        // Best-effort: a failure here only means a later notification for
        // this session focuses a generic fallback window instead of this
        // specific one — no data loss, nothing else depends on it.
        void ipc.bindWindowSession(info.session_id).catch(() => {});
        // A brand-new session starts with chat_dir/cwd only, but read it from
        // the daemon rather than synthesising it here — that keeps one source
        // of truth for what the session may touch.
        void get().refreshSessionGrants();
        await get().refreshProvider();
      } catch (e) {
        // Real, observed bug: an uncaught failure here (e.g. goosed briefly
        // down right after a Delete) used to leave `creatingSession: true`
        // forever with no session id — the composer looked alive but every
        // send silently no-opped. Surface the error and drop back to a
        // recoverable (not "stuck loading") state instead. The error text
        // itself is epoch-gated: a newer session action owns the banner now.
        if (epoch === get().sessionEpoch) {
          set({ creatingSession: false, error: String(e) });
        } else {
          set({ creatingSession: false });
        }
      }
    },

    ensureSession: async () => {
      const current = get().sessionId;
      if (current) return current;
      await get().newSession();
      // `newSession()` reports failures via the store's `error` field rather
      // than rethrowing (any session-create callers treat it as recoverable),
      // so it is still the caller's job to detect a failed creation here —
      // the non-null assertion would otherwise lie and hand a `null` session
      // id to callers that assume a real one (e.g. `doSend`'s downstream IPC).
      const created = get().sessionId;
      if (!created) {
        throw new Error(get().error ?? 'Failed to create a new session');
      }
      return created;
    },

    loadSession: async (
      sessionId: string,
      cwd: string,
      title?: string,
      providerId?: string,
      modelId?: string
    ) => {
      // Set from `load_session`'s answer; read in `finally`.
      let replayBusy: boolean | undefined;
      // Set the id first so replayed events (which arrive during the call) match.
      // Clear any force-stop abandonment up front — otherwise reloading a
      // previously force-stopped session would drop its replay events.
      clearStopGrace();
      discardDeltas();
      // A reload of the SAME session (reloadCurrent) reuses whatever
      // provider/model this store already has on file for it; a different
      // or brand-new session (handoff/branch/regenerate — always already on
      // the currently-active provider by construction) starts unknown rather
      // than inheriting a stale value from whatever was loaded before it.
      const prior = get();
      const sameSession = prior.sessionId === sessionId;
      const resolvedProviderId = providerId ?? (sameSession ? prior.sessionProviderId : null);
      const resolvedModelId = modelId ?? (sameSession ? prior.sessionModelId : null);
      // WS8: switching to a DIFFERENT session while this window's turn is in
      // flight — keep that turn running in the background and remember it (see
      // `backgroundSession`); its completion later surfaces as a toast here.
      if (prior.busy && prior.sessionId && prior.sessionId !== sessionId) {
        set({
          backgroundSession: {
            sessionId: prior.sessionId,
            cwd: prior.cwd ?? '',
            title: prior.title,
          },
        });
      }
      // If the user is re-opening the very session we backgrounded (e.g. from
      // the completion toast), it's foreground again — drop any pending
      // background indicator/toast for it.
      if (get().backgroundSession?.sessionId === sessionId) {
        set({ backgroundSession: null, backgroundTurnToast: null });
      }
      // Bump the session epoch so an older, still-in-flight loadSession (this
      // window is heavily async) can detect it's stale and skip its finally.
      const epoch = get().sessionEpoch + 1;
      // Best-effort — see the identical bindWindowSession call above.
      void ipc.bindWindowSession(sessionId).catch(() => {});
      set({
        sessionId,
        sessionEpoch: epoch,
        // Loading any other chat ends a watch; `spectateSession` loads with
        // the latch already chosen (#56).
        spectating: spectatePending,
        spectateReturn: spectatePending ? get().spectateReturn : null,
        cwd,
        chatDir: cwd,
        title: title ?? null,
        thinkingEffort: null,
        messages: [],
        error: null,
        errorType: null,
        providerOffline: false,
        busy: true,
        replaying: true,
        sessionProviderId: resolvedProviderId,
        sessionModelId: resolvedModelId,
        sessionConcluded: false,
        concludedReason: null,
        warning: null,
        compactionNotice: null,
        stopPhase: null,
        abandonedSession: null,
        loopSuspected: false,
        subagents: resetSubagents(),
      });
      // A resumed session keeps every grant it accumulated (working folders,
      // attached files), so the approval check needs them back before the
      // first tool call of the resumed turn.
      void get().refreshSessionGrants();
      try {
        // Restore the provider this session was last used with, if it's
        // still around. Under BigTiny provider is PER-SESSION — resolved from
        // the session's metadata at send time — so this stamps only this
        // session (set_session_provider PATCHes its config); it must NOT flip
        // the global active provider, which would cascade into other open
        // windows. If nothing currently configured matches, the profile was
        // deleted since this chat was last used — don't touch anything;
        // instead mark it concluded so the composer blocks new sends while
        // still showing the history below.
        const providers = await ipc.listProviders();
        // Every post-await set below re-checks the epoch: a New Chat / newer
        // loadSession that started during an await must not have this stale
        // load's mode/effort/concluded clobber its state (the finally block
        // was already guarded this way; the mid-try sets were not).
        if (epoch !== get().sessionEpoch) return;
        if (resolvedProviderId && resolvedModelId) {
          const matched = findMatchingProvider(providers, resolvedProviderId, resolvedModelId);
          if (matched && !get().spectating) {
            // Not while spectating: a watch window is a read-only view of a
            // delegate that is running RIGHT NOW, and this PATCHes the session's
            // provider config. Re-stamping a live delegate mid-turn with values
            // this window merely read off a status event is a write nobody
            // asked for. The stamp is still resolved above, so the badge below
            // labels the window correctly either way.
            await ipc.setSessionProvider(sessionId, matched.id, resolvedModelId);
          } else if (!matched && epoch === get().sessionEpoch) {
            set({ sessionConcluded: true });
          }
        }
        const info = await ipc.loadSession(sessionId, cwd);
        if (epoch !== get().sessionEpoch) return;
        replayBusy = info.busy;
        // The transcript, applied by the live handlers but committed to the
        // store in one write: one render for the whole chat, not one per row.
        if (info.replay?.length) {
          runBatched(() => {
            for (const { event, payload } of info.replay ?? []) {
              replayHandlers.get(event)?.(payload as never);
            }
            flushDeltas();
          });
        }
        set((s) => ({
          thinkingEffort: info.thinking_effort,
          isDefaultFolder: info.is_default_folder,
          // The engine's record of the chat's card, when the caller didn't
          // know it: otherwise the badge (and anything keyed on the card)
          // falls back to the global default.
          ...(info.provider_id && !s.sessionProviderId
            ? { sessionProviderId: info.provider_id, sessionModelId: info.model_id }
            : null),
          // Opened from somewhere that didn't know its folder (a full-text
          // search hit): the engine's record of it.
          ...(cwd ? {} : { cwd: info.cwd, chatDir: info.cwd }),
        }));
        // The provider list is already in hand: no second fetch.
        await get().refreshProvider(providers);
      } catch (e) {
        if (epoch === get().sessionEpoch) set({ error: String(e) });
      } finally {
        // WS8: if the user already moved on to a different session (New Chat
        // or another loadSession) while this replay was in flight, the captured
        // epoch no longer matches — skip applying the replay-completion state
        // entirely, or it would clobber whatever the newer session now holds.
        if (epoch !== get().sessionEpoch) {
          discardDeltas();
        } else {
          // Apply any buffered replay tail before closing the open message — else
          // a pending rAF flush lands on a closed message and spawns a spurious
          // trailing assistant message (Round-5 coalescing interaction).
          flushDeltas();
          // If this session's turn is still genuinely in flight (Expand
          // mid-stream, or just resuming a session another window/process is
          // actively driving), `session/load`'s replay doesn't reliably convey
          // that — check fresh rather than assume idle, so the progress
          // indicator reflects reality instead of looking stalled. Re-open the
          // last message when it's the in-progress assistant turn so further
          // streamed deltas append to it instead of spawning a duplicate bubble.
          // `load_session` answers this itself; ask separately only when the
          // load failed before it could.
          const stillBusy = replayBusy ?? (await ipc.isSessionBusy(sessionId).catch(() => false));
          // Re-check the epoch *after* the await above: a New Chat / session
          // switch could have landed during the `isSessionBusy` round-trip
          // (its UI cost is hidden while replay's placeholder is up), in which
          // case this finally must NOT clobber the newer session's state with
          // this stale replay's busy/messages — same guard the epoch check at
          // the top of this block provides, but covering the awaited gap too.
          if (epoch === get().sessionEpoch) {
            set((s) => {
              const msgs = closeOpen(s.messages);
              if (stillBusy) {
                const last = msgs[msgs.length - 1];
                if (last?.role === 'assistant') msgs[msgs.length - 1] = { ...last, open: true };
              }
              return { busy: stillBusy, replaying: false, messages: msgs };
            });
          }
        }
      }
    },

    cancel: async () => {
      const sid = get().sessionId;
      if (!sid || !get().busy || get().stopPhase) return;
      // Send the cancel notification, but DON'T optimistically release the UI
      // (Round-5). goosed's `session/cancel` is fire-and-forget; if its call to
      // a remote provider is genuinely hung it may never wind down. So we stay
      // "stopping" and give goosed a grace period to actually finish. If a
      // completion/error arrives first, onComplete/onChatError clear this. If
      // the grace elapses, escalate to a user-clickable Force Stop.
      set({ stopPhase: 'stopping' });
      void ipc.cancelPrompt(sid).catch((e) => set({ error: String(e) }));
      clearStopGrace();
      stopGraceTimer = setTimeout(() => {
        stopGraceTimer = null;
        if (get().busy && get().stopPhase === 'stopping') set({ stopPhase: 'forceable' });
      }, STOP_GRACE_MS);
    },

    forceStop: () => {
      clearStopGrace();
      discardDeltas();
      const sid = get().sessionId;
      set((s) => ({
        busy: false,
        stopPhase: null,
        // Abandon this turn so any late stream events for it are dropped by
        // `forActive` until the next send() starts a fresh turn.
        abandonedSession: sid,
        messages: closeOpen(s.messages),
        warning: 'Stopped. Kitty may still be finishing this turn in the background.',
        loopSuspected: false,
        subagents: resetSubagents(),
        // An explicit Force Stop overrides the reasoning-cap's own automatic
        // cancel-then-ask-for-an-answer flow — no surprise follow-up after
        // the user deliberately kills a turn themselves.
      }));
    },

    dismissLoopWarning: () => set({ loopSuspected: false }),

    reloadCurrent: async () => {
      const { sessionId, cwd, title } = get();
      if (sessionId && cwd) await get().loadSession(sessionId, cwd, title ?? undefined);
    },

    setThinkingEffort: async (value: string) => {
      let sessionId = get().sessionId;
      try {
        // A window with no chat yet shows the picker too; choosing a level
        // creates the chat first, the way picking a provider does.
        if (!sessionId) sessionId = await get().ensureSession();
        const thinkingEffort = await ipc.setThinkingEffort(sessionId, value);
        set({ thinkingEffort });
      } catch (e) {
        set({ error: String(e) });
      }
    },

    addDroppedPaths: async (paths: string[]) => {
      if (!paths.length) return;
      // Placeholder chips (FileChips) so a slow inspect/read/session-create
      // isn't silently invisible — cleared in `finally` regardless of outcome.
      // Dedupe against already-pending paths: dropping the same file twice
      // before the first pass finishes would otherwise render two chips with
      // the identical `key={path}` (React key collision) and double-process
      // the file.
      set((s) => {
        const pending = new Set(s.pendingAttachments);
        return {
          pendingAttachments: [...s.pendingAttachments, ...paths.filter((p) => !pending.has(p))],
        };
      });
      try {
        const inspected = await ipc.inspectPaths(paths);
        // Resolve every attachment to a real, openable path *before* anything
        // below looks at its name or hands it to a provider.
        //
        // On Android a picked file is a `content://` URI, not a path: there is
        // no file to read, and the URI's last segment is the storage
        // provider's internal document id (`msf%3A1000000123`) rather than a
        // filename. Every decision downstream is name- or path-based, so all
        // of them were wrong on that platform — the image check below tested a
        // document id against a list of extensions, `readFileAny` had nothing
        // to open, and the model was handed a URI it correctly reported having
        // no tool for.
        //
        // `stageAttachments` copies anything unreachable into the session's
        // working directory (through the ContentResolver when it is a URI) and
        // returns the real display name. A path a tool can already open is
        // passed through untouched, so desktop pays nothing for this.
        let infos = await stageAttachments(inspected);
        // The active model can't see images at all — drop them here, before
        // they ever reach droppedFiles/inlineFileAsAttachment, rather than
        // sending a picture a text-only model will just fail (or silently
        // ignore) on. Non-image files in the same drop still go through.
        if (
          !modelAcceptsImages(
            get().model,
            get().providerSupportsVision,
            get().providerAcceptsImages
          )
        ) {
          const rejected = infos.filter((f) => !f.is_dir && isImageFileName(f.name));
          if (rejected.length) {
            infos = infos.filter((f) => !rejected.includes(f));
            set({
              warning: `The active model doesn't support images — skipped: ${rejected.map((f) => f.name).join(', ')}.`,
            });
          }
        }
        // A folder would be refused on send: say so now, and keep the rest.
        if (!mayUseFolders(useAccessStore.getState(), get().sessionId)) {
          const folders = infos.filter((f) => f.is_dir);
          if (folders.length) {
            infos = infos.filter((f) => !f.is_dir);
            set({
              warning: `This chat’s provider keeps it to its own folder — skipped: ${folders.map((f) => f.name).join(', ')}. Attach the files you need instead.`,
            });
          }
        }
        if (!infos.length) return;
        // Untrusted-provider warning (Round-2 item 13) — non-blocking, never bans.
        warnIfUntrusted(infos.length === 1 ? 'This file' : 'These files');
        // Which of the two handoffs a drop gets is now decided by what the
        // provider can actually do, not by a mode the user had to set.
        //
        // Handing over a *path* is the better deal whenever it's possible: the
        // model reads only what it needs, and a 200MB CSV costs no context.
        // But it is worse than useless against a provider with no filesystem
        // tools — the model gets a path it can never open. So a toolless
        // provider inlines the file's content instead, which is the only
        // handoff that can work there.
        if (!get().providerHasTools) {
          for (const f of infos) await inlineFileAsAttachment(f);
          return;
        }
        // Hand paths to the filesystem tools (works for any file type).
        // Already staged above, so every path here is one a tool can open.
        set((s) => {
          const seen = new Set(s.droppedFiles.map((f) => f.path));
          return { droppedFiles: [...s.droppedFiles, ...infos.filter((f) => !seen.has(f.path))] };
        });
      } catch (e) {
        set({ error: String(e) });
      } finally {
        const droppedPathSet = new Set(paths);
        set((s) => ({
          pendingAttachments: s.pendingAttachments.filter((p) => !droppedPathSet.has(p)),
        }));
      }
    },

    removeDroppedPath: (path: string) =>
      set((s) => ({ droppedFiles: s.droppedFiles.filter((f) => f.path !== path) })),

    setWorkingDir: async (folder: string) => {
      // Agentic mode only (the folder-chip button that calls this doesn't
      // render in chat mode at all): repoints the *current* session's cwd
      // in place instead of forking a new session, so BigTiny's directory
      // sandbox (bigtiny/agent/sandbox.py) can allow both the session's
      // original chat_dir and this newly-set directory at once — forking
      // would otherwise leave a brand-new session that never knew the
      // original folder, defeating the whole "chat_dir + set context dir"
      // allowance. Falls back to creating a session if somehow called with
      // none active yet (defensive; not a reachable path from the UI today).
      const s = get();
      if (!s.sessionId) {
        await get().newSession(folder);
        return;
      }
      const sid = s.sessionId;
      try {
        await ipc.setSessionContextDir(sid, folder);
        // A session switch that landed mid-await must not have the OLD
        // session's folder stamped onto the new one.
        if (get().sessionId !== sid) return;
        set({ cwd: folder, isDefaultFolder: false });
        // Working folders accumulate daemon-side; re-read rather than guessing
        // at the union here.
        void get().refreshSessionGrants();
      } catch (e) {
        set({ error: String(e) });
      }
    },

    resetWorkingDir: async () => {
      // "Return to thought partner": repoint the session back to a fresh
      // private per-chat folder (the default state). No-op if there's no
      // session yet or it's already in the default state.
      const s = get();
      if (!s.sessionId || s.isDefaultFolder) return;
      const sid = s.sessionId;
      try {
        const info = await ipc.resetSessionContextDir(sid);
        // Same mid-await session-switch guard as setWorkingDir above.
        if (get().sessionId !== sid) return;
        set({ cwd: info.cwd, chatDir: info.cwd, isDefaultFolder: info.is_default_folder });
        void get().refreshSessionGrants();
      } catch (e) {
        set({ error: String(e) });
      }
    },

    refreshSessionGrants: async () => {
      const sid = get().sessionId;
      if (!sid) {
        set({ sessionGrants: null });
        return;
      }
      try {
        const grants = await ipc.listSessionAllowedDirs(sid);
        // The session can change while this is in flight; a late reply must
        // not attach one chat's grants to another's approval decisions.
        if (get().sessionId !== sid) return;
        set({ sessionGrants: grants });
      } catch (e) {
        // Deliberately non-fatal and non-clearing: without grants the approval
        // check falls back to chat_dir/cwd, which only prompts *more* often.
        console.warn('listSessionAllowedDirs failed; keeping the previous grants', e);
      }
    },

    addPastedText: (text: string, label?: string) => {
      set((s) => ({
        attachments: [
          ...s.attachments,
          {
            id: newId(),
            label: label ?? `Pasted text — ${text.trim().split(/\s+/).length} words`,
            content: text,
          },
        ],
      }));
      warnIfUntrusted(label ? `"${label}"` : 'This pasted text');
    },

    removeAttachment: (id: string) =>
      set((s) => ({ attachments: s.attachments.filter((a) => a.id !== id) })),
    toggleAttachmentPinned: (id: string) =>
      set((s) => ({
        attachments: s.attachments.map((a) => (a.id === id ? { ...a, pinned: !a.pinned } : a)),
      })),

    composerPrefill: null,
    setComposerPrefill: (text) => set({ composerPrefill: text }),
    incomingCopying: false,

    addPendingImage: (mime: string, dataUrl: string) => {
      if (
        !modelAcceptsImages(get().model, get().providerSupportsVision, get().providerAcceptsImages)
      ) {
        set({ warning: "The active model doesn't support images — the image wasn't attached." });
        return;
      }
      set((s) => ({
        pendingImages: [...s.pendingImages, { id: newId(), mime, data_url: dataUrl }],
      }));
      warnIfUntrusted('This image');
    },

    removePendingImage: (id: string) =>
      set((s) => ({ pendingImages: s.pendingImages.filter((p) => p.id !== id) })),

    exportSession: async (upToIndex?: number) => {
      const { sessionId, messages, title } = get();
      if (!sessionId || messages.length === 0) return;
      const base = (title || 'kitty-chat')
        .replace(/[\\/:*?"<>|]/g, '_')
        .trim()
        .slice(0, 80);
      const path = await pickSavePath(`${base}.chatml`);
      if (!path) return;
      try {
        await ipc.exportChatml([sessionId], path, upToIndex != null ? upToIndex + 1 : null);
      } catch (e) {
        set({ error: String(e) });
      }
    },

    branch: async (uiIndex: number) => {
      const { sessionId, cwd, title } = get();
      if (!sessionId || !cwd) return;
      try {
        // Keep history up to and including the clicked message, diverge after.
        const info = await ipc.forkSession(sessionId, cwd, uiIndex + 1);
        set({ title: title ? `Branch of ${title}` : 'Branch' });
        await get().loadSession(info.session_id, info.cwd, get().title ?? undefined);
      } catch (e) {
        set({ error: String(e) });
      }
    },

    regenerate: async (assistantIndex: number) => {
      const { sessionId, messages, busy } = get();
      // `sendInFlight` gate too: send() commits `busy` only
      // after their own awaits, so without it a regenerate could slip in and
      // start a second turn while the first is still being prepared.
      if (!sessionId || busy || sendInFlight) return;
      const target = messages[assistantIndex];
      if (!target || target.role !== 'assistant') return;
      // The latest answer only (decision #39): an older one cannot be
      // replaced in place, and appending a new answer to the end of the chat
      // for it would read as an answer to the wrong question.
      if (
        messages.slice(assistantIndex + 1).some((m) => m.role === 'assistant' || m.role === 'user')
      )
        return;
      // A cartridge's deliverable is run again by the engine, the same way,
      // rather than asked of the chat's own model; the chat reloads with the
      // new one when it is done (`CartridgeRunCard`).
      const cartridges = useCartridgeStore.getState();
      const sessionRuns = cartridges.runs.filter((r) => r.session_id === sessionId);
      const delivering = runDelivering(sessionRuns, target.text);
      if (delivering) {
        if (hasLiveRun(sessionRuns, sessionId)) return;
        try {
          await cartridges.rerun(delivering.id, delivering.variant);
        } catch (e) {
          set({ error: String(e) });
        }
        return;
      }

      // The same chat asks its last question again (the backend re-sends the
      // original turn, images and inlined documents included, with a note to
      // reconsider). The answer being replaced is collapsed, not removed.
      clearStopGrace();
      discardDeltas();
      set((s) => {
        const msgs = s.messages.slice();
        msgs[assistantIndex] = { ...msgs[assistantIndex], superseded: true };
        return {
          messages: msgs,
          busy: true,
          error: null,
          errorType: null,
          providerOffline: false,
          stopPhase: null,
          abandonedSession: null,
          loopSuspected: false,
        };
      });
      try {
        lastSentAt = performance.now();
        lastSentProvider = get().providerName;
        lastSentModel = get().model;
        await beginTurnOutputs(sessionId);
        await ipc.regenerateLast(sessionId);
      } catch (e) {
        // The reconsidered turn never started — un-collapse the original
        // answer, or it stays hidden behind "Previous attempt" with no
        // replacement and no way back. Identity-checked: a session reset
        // during the await may have replaced the list entirely.
        set((s) => {
          const msgs = s.messages.slice();
          if (msgs[assistantIndex]?.id === target.id) {
            msgs[assistantIndex] = { ...msgs[assistantIndex], superseded: false };
          }
          return { messages: msgs, busy: false, error: String(e) };
        });
      }
    },

    send: async (
      text: string,
      opts?: {
        debate?: boolean;
        cartridge?: string;
        tidy?: boolean;
        schedule?: boolean;
        ssh?: boolean;
      }
    ) => {
      const trimmed = text.trim();
      const debate = opts?.debate ?? false;
      const cartridge = opts?.cartridge;
      const tidy = opts?.tidy ?? false;
      const schedule = opts?.schedule ?? false;
      const ssh = opts?.ssh ?? false;
      // A chat runs one thing at a time: no turn while a cartridge runs.
      const sid = get().sessionId;
      if (sid && hasLiveRun(useCartridgeStore.getState().runs, sid)) return;
      // A command with nothing to work on is the composer's hint to show.
      if (cartridge && !trimmed && !get().attachments.length && !get().droppedFiles.length) return;
      // So does a scheduled task: `/schedule` alone has nothing to schedule.
      if (schedule && !trimmed) return;
      // Nor does `/ssh` alone say what to do on the server.
      if (ssh && !trimmed) return;
      // `/debate` alone is a request too: the brief says what to do. So is a
      // cartridge command alone, which runs its default request on what is
      // attached.
      if (
        sendInFlight ||
        get().busy ||
        !(debate || cartridge || hasSomethingToSend(trimmed, get()))
      ) {
        return;
      }
      // Acquire the synchronous in-flight guard BEFORE any await — `busy` is
      // only committed later (after ensureSession/image reads below), so a
      // rapid double-submit (double-Enter) would otherwise both pass this gate
      // and enqueue two prompts.
      sendInFlight = true;
      try {
        await doSend(trimmed, undefined, debate, cartridge, tidy, schedule, ssh);
      } finally {
        sendInFlight = false;
      }
    },

    bindEvents: () => {
      if (bound) return;
      bound = true;

      // Events count only for the active session, and never for a turn the user
      // force-stopped (Round-5) — that abandonment is cleared when the next
      // send() starts a fresh turn on the session.
      const forActive = (sid: string) => get().sessionId === sid && get().abandonedSession !== sid;

      // Append a text/reasoning chunk to the open message of `role`, opening a new
      // one (and closing any prior open message) when the turn changes.
      const appendChunk = (role: 'user' | 'assistant', field: 'text' | 'reasoning', text: string) =>
        set((s) => {
          const msgs = s.messages.slice();
          const last = msgs[msgs.length - 1];
          if (last && last.role === role && last.open) {
            msgs[msgs.length - 1] = { ...last, [field]: last[field] + text };
            return { messages: msgs };
          }
          const closed = closeOpen(msgs);
          closed.push({
            id: newId(),
            role,
            text: field === 'text' ? text : '',
            reasoning: field === 'reasoning' ? text : '',
            toolCalls: [],
            streaming: role === 'assistant',
            open: true,
          });
          return { messages: closed };
        });

      const queueIfDraining = (event: string, payload: { session_id: string }) => {
        if (overlayDrainTarget === payload.session_id) {
          overlayDrainQueue.push({ event, payload });
          return true;
        }
        return false;
      };

      const handleMessageDelta = (e: { session_id: string; text: string }) => {
        if (forActive(e.session_id)) bufferDelta('text', e.text);
      };
      const handleReasoningDelta = (e: { session_id: string; text: string }) => {
        if (forActive(e.session_id)) bufferDelta('reasoning', e.text);
      };
      replayHandlers.set('chat://message-delta', handleMessageDelta);
      replayHandlers.set('chat://reasoning-delta', handleReasoningDelta);
      void onMessageDelta((e) => {
        if (!queueIfDraining('chat://message-delta', e)) handleMessageDelta(e);
      });
      void onReasoningDelta((e) => {
        if (!queueIfDraining('chat://reasoning-delta', e)) handleReasoningDelta(e);
      });
      const handleUserMessage: Parameters<typeof onUserMessage>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        flushDeltas(); // keep a replayed user turn after any buffered agent text
        // Strip any client-side prompt preamble before it's stored in
        // Message.text so a resumed session doesn't show it raw. The
        // `<recipe>` wrapper is historical -- nothing produces one now that
        // recipes are gone -- but sessions recorded before that still carry it
        // on any turn, so replay keeps stripping it,
        // so it's stripped from every user message; the system-prompt/
        // strip-reasoning wrappers only ever wrap a session's first turn (see
        // stripPromptPreamble's doc comment). On a recipe-invoked first turn
        // the recipe wrapper is outermost, so strip it first, then the rest.
        const isFirst = get().messages.length === 0;
        const withoutRecipe = stripRecipeWrapper(e.text);
        appendChunk(
          'user',
          'text',
          stripInternalMarkers(isFirst ? stripPromptPreamble(withoutRecipe) : withoutRecipe)
        );
        // A resumed turn's attachment chips (the backend parses them back out
        // of the stored text), so it looks as it did when it was sent.
        if (e.attachments?.length) {
          set((s) => {
            const msgs = s.messages.slice();
            const last = msgs[msgs.length - 1];
            if (last?.role === 'user')
              msgs[msgs.length - 1] = { ...last, attachedFiles: e.attachments };
            return { messages: msgs };
          });
        }
      };
      replayHandlers.set('chat://user-message', handleUserMessage);
      void onUserMessage((e) => {
        if (!queueIfDraining('chat://user-message', e)) handleUserMessage(e);
      });
      // Replay of a "Regenerate": the answer before it was replaced by the
      // one that follows, so collapse it and let the next answer open anew.
      // Something about how this reply is being produced (a failover, the
      // step limit): a line under the reply, and for a failover, the model
      // the reply is credited to.
      const handleChatNotice: Parameters<typeof onChatNotice>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        flushDeltas();
        const text = noticeText(e);
        set((s) => {
          const msgs = s.messages.slice();
          const last = msgs[msgs.length - 1];
          const model = e.kind === 'failover' && e.model ? { model: e.model } : {};
          if (
            last?.role === 'assistant' &&
            (last.open || isStragglerAssistantMessage(last, s.busy))
          ) {
            msgs[msgs.length - 1] = { ...last, ...model, notices: [...(last.notices ?? []), text] };
            return { messages: msgs };
          }
          const closed = closeOpen(msgs);
          closed.push({
            id: newId(),
            role: 'assistant',
            text: '',
            reasoning: '',
            toolCalls: [],
            streaming: true,
            open: true,
            notices: [text],
            ...model,
          });
          return { messages: closed };
        });
      };
      replayHandlers.set('chat://notice', handleChatNotice);
      void onChatNotice((e) => {
        if (!queueIfDraining('chat://notice', e)) handleChatNotice(e);
      });
      const handleSuperseded: Parameters<typeof onSuperseded>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        flushDeltas();
        set((s) => {
          const msgs = s.messages.slice();
          const last = msgs[msgs.length - 1];
          if (last?.role !== 'assistant') return {};
          msgs[msgs.length - 1] = { ...last, superseded: true, open: false, streaming: false };
          return { messages: msgs };
        });
      };
      replayHandlers.set('chat://superseded', handleSuperseded);
      void onSuperseded((e) => {
        if (!queueIfDraining('chat://superseded', e)) handleSuperseded(e);
      });

      const handleMemoryRecall: Parameters<typeof onMemoryRecall>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        flushDeltas();
        set((s) => {
          let msgs = s.messages.slice();
          let last = msgs[msgs.length - 1];
          if (!(
            last &&
            last.role === 'assistant' &&
            (last.open || isStragglerAssistantMessage(last, s.busy))
          )) {
            msgs = closeOpen(msgs);
            last = {
              id: newId(),
              role: 'assistant',
              text: '',
              reasoning: '',
              toolCalls: [],
              streaming: !s.replaying,
              open: true,
            };
            msgs.push(last);
          } else {
            last = { ...last };
            msgs[msgs.length - 1] = last;
          }
          last.memoryRecall = e.recall;
          return { messages: msgs };
        });
      };
      replayHandlers.set('chat://memory-recall', handleMemoryRecall);
      if (typeof onMemoryRecall === 'function') {
        void onMemoryRecall((e) => {
          if (!queueIfDraining('chat://memory-recall', e)) handleMemoryRecall(e);
        });
      }

      const handleToolCall: Parameters<typeof onToolCall>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        flushDeltas(); // tool cards must land after the streamed text before them

        const u: ToolCallUpdate = e.update;
        // The ACP tool-call id is authoritative when present; fall back to a
        // stable per-call signature (tool + input) when a backend omits it —
        // otherwise every id-less call would read as `''` and ALL of them
        // would merge onto the single `toolCalls[0]` slot, overwriting each
        // other's title/status/output.
        const id =
          String(u.toolCallId ?? '').trim() !== ''
            ? String(u.toolCallId)
            : `#${String(u.title ?? u.kind ?? 'tool')}:${JSON.stringify(u.rawInput ?? {})}`;
        // A resumed session's cards are rebuilt from the paths its tool calls
        // wrote to (a live turn's are found by listing `outputs` when it ends:
        // `finishTurnOutputs`). A path inside a subfolder of `outputs` belongs
        // to that top-level folder.
        const g0 = get();
        const derived = g0.replaying ? deriveArtifact(u, g0.cwd) : null;
        const entry = derived && g0.cwd ? outputEntryOf(derived.path, g0.cwd) : null;
        set((s) => {
          let msgs = s.messages.slice();
          let last = msgs[msgs.length - 1];
          if (!(
            last &&
            last.role === 'assistant' &&
            (last.open || isStragglerAssistantMessage(last, s.busy))
          )) {
            msgs = closeOpen(msgs);
            last = {
              id: newId(),
              role: 'assistant',
              text: '',
              reasoning: '',
              toolCalls: [],
              streaming: true,
              open: true,
            };
            msgs.push(last);
          } else {
            last = { ...last };
            msgs[msgs.length - 1] = last;
          }
          // Whatever the model said before the daemon had to collect its
          // specialist reports was written without them — keep it as a draft,
          // out of the answer bubble, for the real answer that follows.
          if (e.phase === 'tool_call' && last.text && isAutoSpecialistCollection(u)) {
            last.draftText = last.draftText ? `${last.draftText}\n\n${last.text}` : last.text;
            last.text = '';
          }
          const toolCalls = last.toolCalls.slice();
          const existing = toolCalls.findIndex((t) => t.id === id);
          const prev = existing >= 0 ? toolCalls[existing] : undefined;
          // A call the engine answers itself may show only its result. Either
          // way a new card means the text before it was a step of its own.
          if ((e.phase === 'tool_call' || !prev) && last.text.trim()) last.textPaused = true;
          const meta = extractGooseToolMeta(u);
          const merged: ToolCall = {
            id,
            title: prev?.title ?? String(u.title ?? u.kind ?? 'tool'),
            status:
              u.status != null
                ? String(u.status)
                : (prev?.status ?? (e.phase === 'tool_call' ? 'pending' : 'running')),
            input: u.rawInput ?? prev?.input,
            output: u.rawOutput ?? u.content ?? prev?.output,
            toolName: prev?.toolName ?? meta.toolName,
            extensionName: prev?.extensionName ?? meta.extensionName,
            truncated: u.truncated === true || prev?.truncated,
            daemonToolCallId:
              typeof u.daemonToolCallId === 'string' ? u.daemonToolCallId : prev?.daemonToolCallId,
          };
          if (existing >= 0) toolCalls[existing] = merged;
          else toolCalls.push(merged);
          last.toolCalls = toolCalls;

          if (entry && !last.outputs?.some((o) => outputKey(o.name) === outputKey(entry.name))) {
            last.outputs = [
              ...(last.outputs ?? []),
              { name: entry.name, path: entry.path, ...(entry.nested ? { isDir: true } : {}) },
            ];
            last.outputsCwd = g0.cwd ?? undefined;
          }
          return { messages: msgs };
        });
      };
      replayHandlers.set('chat://tool-call', handleToolCall);
      void onToolCall((e) => {
        if (!queueIfDraining('chat://tool-call', e)) handleToolCall(e);
      });

      const handleSessionTitle: Parameters<typeof onSessionTitle>[0] = (e) => {
        if (forActive(e.session_id)) set({ title: e.title });
      };
      replayHandlers.set('chat://session-title', handleSessionTitle);
      void onSessionTitle((e) => {
        if (!queueIfDraining('chat://session-title', e)) handleSessionTitle(e);
      });
      // Renamed in another window (or titled as a branch) (#48).
      const handleSessionRenamed: Parameters<typeof onSessionRenamed>[0] = (e) => {
        if (get().sessionId === e.sessionId) set({ title: e.title });
      };
      replayHandlers.set('chat://session-renamed', handleSessionRenamed);
      void onSessionRenamed((e) => {
        if (overlayDrainTarget === e.sessionId) {
          overlayDrainQueue.push({ event: 'chat://session-renamed', payload: e });
          return;
        }
        handleSessionRenamed(e);
      });

      void onProviderHealth((h) => {
        // About one provider card; only a chat on that card is affected (#9).
        if (h.provider_id !== get().sessionProviderId) return;
        set((s) => ({
          providerOffline: !h.reachable,
          providerHost: h.host ?? s.providerHost,
          // The provider answering again resolves the error card that said it
          // couldn't be reached. Only the `providerOffline` banner used to
          // clear here, leaving the card below it still reporting a problem
          // that had gone away — with nothing but a restart to clear it.
          // Narrow on purpose: an unrelated failure (bad key, context
          // overflow) is not fixed by the host coming back, so it stays.
          ...(h.reachable && isConnectivityError(s.error, s.errorType)
            ? { error: null, errorType: null }
            : null),
        }));
      });
      // Provider (de)activated → re-sync provider-derived state immediately so the
      // UI doesn't drift until the next session or health tick (Round-2 item 4).
      // Also clear a stale "can't reach the provider" banner — whatever failed
      // belonged to the old provider, and activate_provider itself now
      // health-gates the switch, so the newly-active one is already known-good.
      //
      // Deliberately NOT rebinding/reloading this window's session here:
      // provider is per-session now (each session's metadata carries its own
      // provider/model, resolved at send time). activate_provider already
      // stamped the *invoking* window's session with the new provider, so this
      // handler only refreshes the badge state — a broadcast-based rebind of
      // every open window's session is exactly the cross-window leak it used
      // to cause (pick a provider in window 2 → window 1 switched too).
      // A card's reasoning ladder was (re)detected. Only this chat's card
      // matters; when the card isn't known yet, refetch anyway — the backend
      // resolves the chat's card itself.
      void onEffortDetected((payload) => {
        const s = get();
        if (s.sessionId === null) {
          // No chat yet: the picker shows the card a new chat would use.
          if (!s.creatingSession) void get().refreshProvider();
          return;
        }
        if (s.sessionProviderId && s.sessionProviderId !== payload.provider_id) return;
        const sessionId = s.sessionId;
        void ipc
          .getThinkingEffort(sessionId)
          .then((thinkingEffort) => {
            if (get().sessionId === sessionId) set({ thinkingEffort });
          })
          .catch(() => {});
      });
      void onProviderActivated((payload) => {
        set((s) => ({
          providerOffline: false,
          // Same reasoning as the banner: an error *about the provider* (can't
          // reach it, bad key, out of credits) describes the one we just
          // switched away from, so its card goes with it. A conversation-level
          // failure is left alone — switching providers didn't fix that.
          ...(isProviderScopedError(s.errorType) ? { error: null, errorType: null } : null),
          // Update THIS window's live-session stamp in place when the switch
          // targeted it (payload.session_id matches). Without this, refreshProvider
          // below re-derived against the stale sessionProviderId/sessionModelId and
          // the pill kept showing the old provider/model until a session reload.
          // A broadcast for another window's session (or a global, session-less
          // activation) leaves this window's stamp untouched — the per-session
          // isolation the payload-less version could not express.
          ...(payload.session_id !== null && payload.session_id === s.sessionId
            ? { sessionProviderId: payload.provider_id, sessionModelId: payload.model }
            : null),
        }));
        void get().refreshProvider();
      });
      // A session was deleted (any window, e.g. the sidebar's kebab menu) —
      // if it's the one *this* window currently has open, drop into a blank
      // "new chat" state rather than leaving the chat view pointed at a now-
      // nonexistent session (same reset shape onSessionsCleared uses below;
      // no new goosed session needed, ensureSession() lazily makes one on the
      // next send()).
      void onSessionDeleted((sessionId) => {
        if (get().sessionId === sessionId) {
          recentOwnSessionDeleteAt = Date.now();
          clearStopGrace();
          discardDeltas();
          set({
            sessionId: null,
            cwd: null,
            chatDir: null,
            sessionGrants: null,
            title: null,
            thinkingEffort: null,
            isDefaultFolder: true,
            sessionProviderId: null,
            sessionModelId: null,
            sessionConcluded: false,
            concludedReason: null,
            replaying: false,
            messages: [],
            droppedFiles: [],
            attachments: [],
            pendingImages: [],
            pendingAttachments: [],
            error: null,
            errorType: null,
            providerOffline: false,
            busy: false,
            warning: null,
            compactionNotice: null,
            stopPhase: null,
            abandonedSession: null,
            loopSuspected: false,
          });
        }
      });
      // A completion/failure notification was clicked for a session no window
      // was currently bound to (the window that had it switched to a
      // different chat before the task finished) — Rust picked exactly this
      // window as the fallback target (`windows::focus_or_open_session`);
      // reload the session the same way Expand's handoff does.
      void onAdoptSession((info) => {
        if ((info as { overlay_run?: boolean }).overlay_run === true) {
          void get().adoptOverlayRun({
            session_id: info.session_id,
            cwd: info.cwd,
            thinking_effort: info.thinking_effort ?? null,
            is_default_folder: info.is_default_folder ?? true,
            provider_id: info.provider_id ?? null,
            model_id: info.model_id ?? null,
          });
          return;
        }
        void get().adoptSession(info);
      });
      // A tidy deleted its chats and then itself: the window that showed it
      // (now blank, from the deletion just above) says what was done.
      void onTidyDone((e) => {
        if (get().sessionId !== null && get().sessionId !== e.session_id) return;
        const n = e.deleted;
        const failed = e.failed ? ` ${e.failed} could not be deleted.` : '';
        set({ warning: `Tidied: deleted ${n} chat${n === 1 ? '' : 's'}.${failed}` });
      });
      // "Clear all chat history" (Settings → General) run from any window —
      // blank this window's chat too, if it had one open (same reset shape
      // handOffToMain uses; no new goosed session needed, ensureSession()
      // lazily makes one on the next send()).
      void onSessionsCleared(() => {
        if (get().sessionId) {
          clearStopGrace();
          discardDeltas();
          set({
            sessionId: null,
            cwd: null,
            chatDir: null,
            sessionGrants: null,
            title: null,
            thinkingEffort: null,
            isDefaultFolder: true,
            sessionProviderId: null,
            sessionModelId: null,
            sessionConcluded: false,
            concludedReason: null,
            replaying: false,
            messages: [],
            droppedFiles: [],
            attachments: [],
            pendingImages: [],
            pendingAttachments: [],
            error: null,
            errorType: null,
            providerOffline: false,
            busy: false,
            warning: null,
            compactionNotice: null,
            stopPhase: null,
            abandonedSession: null,
            loopSuspected: false,
          });
        }
      });
      // Clipboard-to-Kitty hotkey/tray item (Round-4): the overlay is already
      // shown by the time this fires (Rust dispatches show_overlay first).
      void onClipboardAttach((e) => {
        if (e.kind === 'text') get().addPastedText(e.text, 'Clipboard');
        else get().addPendingImage(e.mime, e.data_url);
      });
      const handleComplete: Parameters<typeof onComplete>[0] = (e) => {
        // WS8: a backgrounded turn (one this window abandoned via New Chat /
        // switching sessions, which we deliberately keep running) finished
        // while we moved on — drop the "still running" indicator and surface a
        // completion toast whose action reopens that chat and scrolls to the
        // new output (loadSession replays + auto-scrolls on the message list).
        const bg = get().backgroundSession;
        if (bg && e.session_id === bg.sessionId) {
          set({ backgroundSession: null, backgroundTurnToast: { ...bg, ok: true } });
        }
        if (!forActive(e.session_id)) return;
        flushDeltas(); // apply any buffered tail before stamping the final message
        // The turn actually ended — cancel any pending Stop→Force-Stop escalation.
        clearStopGrace();
        const durationMs = lastSentAt != null ? performance.now() - lastSentAt : undefined;
        lastSentAt = null;
        const providerName = lastSentProvider ?? undefined;
        const model = lastSentModel ?? undefined;
        lastSentProvider = null;
        lastSentModel = null;
        const usage = e.result.usage;
        const ttftMs = e.result.timing?.ttftMs;
        const tokensPerSecond = e.result.timing?.tokensPerSecond;
        set((s) => {
          const msgs = closeOpen(s.messages);
          const lastIdx = msgs.length - 1;
          if (lastIdx >= 0 && msgs[lastIdx].role === 'assistant') {
            msgs[lastIdx] = {
              ...msgs[lastIdx],
              durationMs,
              inputTokens: usage?.inputTokens,
              outputTokens: usage?.outputTokens,
              cacheReadTokens: usage?.cacheReadTokens,
              cacheCreationTokens: usage?.cacheCreationTokens,
              ttftMs,
              tokensPerSecond,
              providerName,
              model,
            };
          }
          return {
            busy: false,
            stopPhase: null,
            messages: msgs,
            loopSuspected: false,
          };
        });
        void finishTurnOutputs(e.session_id);
      };
      replayHandlers.set('chat://complete', handleComplete);
      void onComplete((e) => {
        if (!queueIfDraining('chat://complete', e)) handleComplete(e);
      });

      const handleChatError: Parameters<typeof onChatError>[0] = (e) => {
        // Same backgrounded-turn handling as onComplete — a backgrounded turn
        // that FAILED should still surface so the user knows their abandoned
        // chat didn't quietly succeed.
        const bg = get().backgroundSession;
        if (bg && e.session_id === bg.sessionId) {
          set({ backgroundSession: null, backgroundTurnToast: { ...bg, ok: false } });
        }
        if (!forActive(e.session_id)) return;
        flushDeltas();
        clearStopGrace();
        set((s) => ({
          busy: false,
          stopPhase: null,
          error: e.message,
          errorType: e.error_type ?? null,
          messages: closeOpen(s.messages),
          loopSuspected: false,
          // Only context_exceeded is unrecoverable *for this session* — the
          // other classified types (insufficient_credits, auth_failed,
          // network_unreachable) are all "fix something, then resend in the
          // same session" situations, and an unclassified error might well
          // be transient. Context genuinely won't fit regardless of what the
          // user fixes, so that's the one case plain "try again" is the wrong
          // advice (release-fixes item 28). `concludedReason` below is what
          // lets the banner offer compaction — which *does* fix it and keeps
          // the conversation — rather than only "start a new chat".
          sessionConcluded: s.sessionConcluded || e.error_type === 'context_exceeded',
          concludedReason:
            e.error_type === 'context_exceeded' && !s.sessionConcluded
              ? 'context_exceeded'
              : s.concludedReason,
        }));
        void finishTurnOutputs(e.session_id);
      };
      replayHandlers.set('chat://error', handleChatError);
      void onChatError((e) => {
        if (!queueIfDraining('chat://error', e)) handleChatError(e);
      });

      // Reuses `compactionNotice` rather than adding a second banner: this is
      // a context-management notice like the compaction one, and it is
      // immediately followed by a compaction pass. One banner, one dismiss,
      // and it is already cleared everywhere a session changes.
      const handleContextBudget: Parameters<typeof onContextBudget>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        set({
          compactionNotice:
            e.message || 'That turn ended early — the model was close to its context limit.',
        });
      };
      replayHandlers.set('chat://context-budget', handleContextBudget);
      void onContextBudget((e) => {
        if (!queueIfDraining('chat://context-budget', e)) handleContextBudget(e);
      });

      const handleSubagentStatus: Parameters<typeof onSubagentStatus>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        applySubagentStatus(e);
      };
      replayHandlers.set('chat://subagent-status', handleSubagentStatus);
      void onSubagentStatus((e) => {
        if (!queueIfDraining('chat://subagent-status', e)) handleSubagentStatus(e);
      });

      const handleCompaction: Parameters<typeof onCompaction>[0] = (e) => {
        if (!forActive(e.session_id)) return;
        const state = e.memory_slots?.current_state;
        set((s) => ({
          compactionNotice: state
            ? `Context compacted — memory updated: ${state}`
            : 'Older context was compacted into a background summary.',
          // The engine's own forced pass (after an overflow) repaired this
          // chat: reopen it, exactly as a manual Compact would.
          sessionConcluded: s.concludedReason === 'context_exceeded' ? false : s.sessionConcluded,
          concludedReason: s.concludedReason === 'context_exceeded' ? null : s.concludedReason,
        }));
      };
      replayHandlers.set('chat://compaction', handleCompaction);
      void onCompaction((e) => {
        if (!queueIfDraining('chat://compaction', e)) handleCompaction(e);
      });
    },
  };
});
