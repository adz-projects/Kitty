// The ONLY file that calls Tauri `invoke()` / `listen()`. Everything else in the
// frontend goes through these typed wrappers (CLAUDE.md rule 2).

import type { GoogleChatAccount, GoogleOverview, GoogleProblem, GoogleSignIn } from './google';
import type { CartridgeInfo, CartridgeRun } from './cartridges';
import type { ScheduleChangeView, SchedulePlanView, ScheduleSaved } from './schedule';
import type {
  HostFacts,
  FileDiff,
  SshKeyStatus,
  SshOutcome,
  SshOutputLine,
  SshOverview,
  SshPlanView,
  SshScanResult,
  SshScriptView,
  SudoMode,
} from './ssh';
import type { TidyState } from './tidy';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import type { MenuRequest } from '@/lib/contextMenu';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import type {
  AccessLevel,
  AccessOptions,
  ChatUsage,
  AdaptivePathwayEmbeddingStatusPayload,
  AdaptivePathwayMcpStatus,
  PathwayBelief,
  PathwayStats,
  MemorabiliaMcpStatus,
  MemorabiliaItem,
  MemorabiliaStats,
  ChatErrorEvent,
  CompactionEvent,
  CompleteEvent,
  Config,
  DeciderDefaults,
  DeciderFeature,
  DeciderFeatureStats,
  DeciderProbe,
  LocalServer,
  DeciderSettings,
  OvernightSettings,
  OvernightView,
  FileAttachment,
  FileEntry,
  OutputSnapshotEntry,
  FolderData,
  LogEntry,
  McpServer,
  BaconMcpStatus,
  McpServerPatch,
  McpServerSpec,
  MemoryStats,
  SessionAccess,
  SessionAllowedDirs,
  Specialist,
  SpecialistInput,
  SpecialistRun,
  TranscriptRow,
  SubagentStatusEvent,
  LocalModel,
  ModelInfo,
  ProviderAccountView,
  DebateSeat,
  LearningModelSetting,
  SummarizerModelSetting,
  SummarizerRun,
  OpenRouterCredits,
  OverlayDrainResult,
  OverlayHitRect,
  OverlayPromptRequest,
  PathInfo,
  StagedAttachment,
  ProviderProfile,
  ProviderView,
  Setup,
  DownloadProgress,
  EngineRestartState,
  AllowRule,
  ChatNoticeEvent,
  EngineInfo,
  MemoryStatus,
  MemoryRecallEvent,
  UserMessageEvent,
  PendingApproval,
  RestartOutcome,
  Schedule,
  ScheduledTask,
  SessionInfo,
  ProviderActivatedPayload,
  EffortDetectedPayload,
  SessionTitleEvent,
  SetupValidation,
  StackStatusPayload,
  StartupPhase,
  StartupPhasePayload,
  TextDeltaEvent,
  ThinkingEffort,
  ToolCallEvent,
} from './types';

/** Mirrors `commands::v1_import::V1Data`. */
export interface V1Data {
  db_bytes: number;
  has_pathway: boolean;
}

/** Mirrors the daemon's `import::MergeSummary`. */
export interface V1ImportSummary {
  sessions: number;
  sessions_skipped: number;
  messages: number;
  providers: number;
  providers_skipped: number;
  mcp_servers: number;
  mcp_servers_skipped: number;
  hitl_rules: number;
  /** Saved keys that could not be read; those providers need their key again. */
  undecryptable_secrets: number;
  pathway: string;
}

export const ipc = {
  getConfig: () => invoke<Config>('get_config'),
  setConfig: (config: Config) => invoke<void>('set_config', { config }),
  /** Merge only the given fields into the saved config (RFC 7396: `null`
      resets a field to its default). */
  patchConfig: (patch: Record<string, unknown>) => invoke<void>('patch_config', { patch }),
  /** A Kitty V1 install's data waiting to be imported, or null. */
  detectV1Data: () => invoke<V1Data | null>('detect_v1_data'),
  /** Import it; resolves with the engine's counts. */
  importV1Data: () => invoke<V1ImportSummary>('import_v1_data'),
  /** Don't offer the V1 import again. */
  dismissV1Import: () => invoke<void>('dismiss_v1_import'),
  getConfigRecoveryNotice: () => invoke<string | null>('get_config_recovery_notice'),
  hideOverlay: () => invoke<void>('hide_overlay'),
  setOverlayHitRects: (rects: OverlayHitRect[]) => invoke<void>('set_overlay_hit_rects', { rects }),
  submitOverlayPrompt: (request: OverlayPromptRequest) =>
    invoke<void>('submit_overlay_prompt', { request }),
  drainOverlayRun: (sessionId: string) =>
    invoke<OverlayDrainResult>('drain_overlay_run', { sessionId }),
  openSettings: (section?: string, highlight?: string) =>
    invoke<void>('open_settings', { section: section ?? null, highlight: highlight ?? null }),
  /** Feature 5 — always creates a brand-new chat window (never reuses one),
      optionally handing it a session snapshot to adopt on mount (the
      overlay's Expand). Distinct from `setActiveSession`/`getActiveSession`
      below, which remain in place for the unrelated provider
      context-handoff gate (Settings -> Providers). */
  openNewChatWindow: (handoff?: Record<string, unknown> | null) =>
    invoke<void>('open_new_chat_window', { handoff: handoff ?? null }),
  /** One-shot read of *this* window's pending handoff, if Expand created it
      with one — consumed server-side on read, so calling this twice returns
      `null` the second time. */
  getPendingHandoff: () =>
    // `Partial`, because there are two kinds of handoff and only one is a full
    // session snapshot: Expand hands over everything, while a specialist
    // spectate window (`SubagentChip`) hands over just the delegate's session
    // id and a `spectate` marker and lets the new window load the rest.
    invoke<(Partial<SessionInfo> & Record<string, unknown>) | null>('get_pending_handoff'),
  /** Feature 3 — screenshot region capture. Opens the selection window over
      a lightweight preview and resolves once the user confirms a rectangle
      (`null` on Escape/cancel; rejects only on a real failure); the final
      image is a fresh, full-resolution capture of just that region, never the
      preview itself. Kitty's own windows are hidden while it captures. */
  captureScreenshotRegion: () =>
    invoke<{ mime: string; data_url: string } | null>('capture_screenshot_region'),
  /** Selection window's own mount-time read of the preview to show. */
  getScreenshotPreview: () =>
    invoke<[string, number, number, number, number] | null>('get_screenshot_preview'),
  reportScreenshotSelection: (x: number, y: number, width: number, height: number) =>
    invoke<void>('report_screenshot_selection', { x, y, width, height }),
  cancelScreenshotSelection: () => invoke<void>('cancel_screenshot_selection'),
  getStackStatus: () => invoke<StackStatusPayload>('get_stack_status'),
  getStartupPhase: () => invoke<StartupPhase>('get_startup_phase'),
  /** `force` ("Restart anyway") overrides only the other-apps check. */
  restartBackend: (force = false) => invoke<RestartOutcome>('restart_backend', { force }),
  getEngineInfo: () => invoke<EngineInfo>('get_engine_info'),
  /** The error log as plain text, for Copy. */
  logText: () => invoke<string>('log_text'),
  /** The last chat and the unsent messages (Android; see `lib/resume.ts`). */
  getResumeState: () => invoke<unknown>('get_resume_state'),
  setResumeState: (state: unknown) => invoke<void>('set_resume_state', { state }),
  /** Shares and notification taps Android has queued (see `lib/incoming.ts`). */
  takeIncoming: () => invoke<{ intents: unknown[]; copying: boolean }>('take_incoming'),
  saveLogFile: (path: string) => invoke<void>('save_log_file', { path }),
  /** Global hotkeys that could not be registered (e.g. taken by another app). */
  getHotkeyFailures: () => invoke<string[]>('get_hotkey_failures'),
  /** Also refreshes it: applies the memory toggles against the engine. */
  getMemoryStatus: () => invoke<MemoryStatus>('get_memory_status'),
  newSession: (cwd?: string) => invoke<SessionInfo>('new_session', { cwd: cwd ?? null }),
  /** Tells Rust which window is now showing `sessionId` — lets a
      notification for that session later focus this specific window
      instead of a generic fallback. Best-effort; call after any successful
      session establish/switch. */
  bindWindowSession: (sessionId: string) => invoke<void>('bind_window_session', { sessionId }),
  /** Reports whether the app is in the foreground (from the webview's
      `visibilitychange`). On Android this is the only reliable "is the user
      looking?" signal — there's no per-window focus there — and it gates the
      turn-complete notification. Harmless on desktop, where the toast gate uses
      window focus instead. Best-effort. */
  setAppForeground: (foreground: boolean) => invoke<void>('set_app_foreground', { foreground }),
  /** "Set as working directory" (agentic mode) — repoints an existing
      session's cwd in place instead of forking a new session, so BigTiny's
      directory sandbox can allow both the original chat_dir and this newly-
      set directory at once. */
  setSessionContextDir: (sessionId: string, cwd: string) =>
    invoke<void>('set_session_context_dir', { sessionId, cwd }),
  /** "Return to thought partner" — repoint the session back to a fresh private
      per-chat folder (the default, no-project state). Returns the refreshed
      SessionInfo (with `is_default_folder: true`). */
  resetSessionContextDir: (sessionId: string) =>
    invoke<SessionInfo>('reset_session_context_dir', { sessionId }),
  /** `text` is only what the user typed; the backend lays `documents` and
      `attachedPaths` out around it (and takes them apart again on resume). */
  sendPrompt: (
    sessionId: string,
    text: string,
    images?: { mime: string; data_url: string }[],
    attachedPaths?: string[],
    documents?: { label: string; content: string; pinned?: boolean }[],
    /** `/debate`: the backend adds the moderator brief and arms the panel. */
    debate?: boolean,
    /** `/tidy`: Kitty grades the chats, ties the candidates to this chat, and
        this turn proposes which to delete (`bigtiny::tidy`). */
    tidy?: boolean,
    /** `/schedule`: the chat may propose a scheduled task, and the brief
        rides with the request (`bigtiny::schedule`). */
    schedule?: boolean,
    /** `/ssh`: the chat works on the server its request names, and the
        brief rides with the request (`bigtiny::ssh`). */
    ssh?: boolean
  ) =>
    invoke<void>('send_prompt', {
      sessionId,
      text,
      images: images ?? null,
      attachedPaths: attachedPaths ?? null,
      documents: documents ?? null,
      debate: debate ?? null,
      tidy: tidy ?? null,
      schedule: schedule ?? null,
      ssh: ssh ?? null,
    }),
  cancelPrompt: (sessionId: string) => invoke<void>('cancel_prompt', { sessionId }),
  /** Fresh (not client-cached) check of whether `session/prompt` is currently
      in flight for this session — used when adopting a session (Expand
      mid-stream, or just resuming one) so the progress indicator reflects
      reality instead of assuming idle just because `session/load`'s replay
      doesn't reliably convey an in-progress turn. */
  isSessionBusy: (sessionId: string) => invoke<boolean>('is_session_busy', { sessionId }),
  // Widened beyond SessionInfo: the handoff (Expand mid-stream) also carries
  // the overlay's live `messages`/`artifacts` render state, since goosed's
  // own `session/load` replay doesn't reliably include an in-progress turn's
  // not-yet-committed partial content (confirmed real report: switching to
  // the full window while a response is still generating dropped it). The
  // backend command treats this as an opaque JSON blob either way.
  setActiveSession: (info: SessionInfo & Record<string, unknown>) =>
    invoke<void>('set_active_session', { info }),
  getActiveSession: () =>
    invoke<(SessionInfo & Record<string, unknown>) | null>('get_active_session'),
  /** One page of chats, newest first, with the total count. */
  listSessions: (offset = 0, limit = 200) =>
    invoke<{ sessions: Record<string, unknown>[]; total: number }>('list_sessions', {
      offset,
      limit,
    }),
  /** Full-text search over every chat: one result per chat. */
  searchSessions: (query: string) =>
    invoke<{ sessionId: string; title: string; snippet: string | null }[]>('search_sessions', {
      query,
    }),
  /** Whether a chat's memory is paused (incognito). */
  getSessionPause: (sessionId: string) => invoke<boolean>('get_session_pause', { sessionId }),
  /** What limits this chat's model, and whether the user lifted it. `null`:
      what will limit the next chat. */
  getSessionAccess: (sessionId: string | null) =>
    invoke<SessionAccess>('get_session_access', { sessionId }),
  /** Give this one chat full access, or take it back. */
  setSessionFullAccess: (sessionId: string, full: boolean) =>
    invoke<void>('set_session_full_access', { sessionId, full }),
  /** Whether specialists are on for this chat (on unless switched off). */
  getSessionSpecialists: (sessionId: string) =>
    invoke<boolean>('get_session_specialists', { sessionId }),
  /** Switch specialists on or off for one chat. Off: the engine stops
      offering the delegate tools to this chat's model. */
  setSessionSpecialists: (sessionId: string, enabled: boolean) =>
    invoke<void>('set_session_specialists', { sessionId, enabled }),
  /** Ask the chat's last question again (the latest answer only). */
  regenerateLast: (sessionId: string) => invoke<void>('regenerate_last', { sessionId }),
  loadSession: (sessionId: string, cwd: string) =>
    invoke<SessionInfo>('load_session', { sessionId, cwd }),
  deleteSession: (sessionId: string, cwd?: string) =>
    invoke<void>('delete_session', { sessionId, cwd: cwd ?? null }),
  renameSession: (sessionId: string, title: string) =>
    invoke<void>('rename_session', { sessionId, title }),
  /** Settings → General "Clear all chat history" — a standalone destructive
      action, unrelated to provider switching. Returns the number deleted. */
  clearAllSessions: () => invoke<number>('clear_all_sessions'),
  // Chat folders (Round-2 item 15)
  listFolders: () => invoke<FolderData>('list_folders'),
  createFolder: (name: string) => invoke<void>('create_folder', { name }),
  renameFolder: (oldName: string, newName: string) =>
    invoke<void>('rename_folder', { old: oldName, new: newName }),
  deleteFolder: (name: string) => invoke<void>('delete_folder', { name }),
  assignSessionFolder: (sessionId: string, folder: string | null) =>
    invoke<void>('assign_session_folder', { sessionId, folder }),
  // Scheduled tasks — an instruction the agent runs later, one-shot or
  // recurring, with or without the app open.
  listScheduledTasks: () => invoke<ScheduledTask[]>('list_scheduled_tasks'),
  /** Returns the new task's id. `providerId` null = the default card. */
  createScheduledTask: (
    name: string,
    prompt: string,
    cwd: string | null,
    providerId: string | null,
    schedule: Schedule,
    nextFire: string
  ) =>
    invoke<string>('create_scheduled_task', {
      name,
      prompt,
      cwd,
      providerId,
      schedule,
      nextFire,
    }),
  updateScheduledTask: (
    id: string,
    name: string,
    prompt: string,
    cwd: string | null,
    providerId: string | null,
    schedule: Schedule,
    nextFire: string,
    enabled: boolean
  ) =>
    invoke<void>('update_scheduled_task', {
      id,
      name,
      prompt,
      cwd,
      providerId,
      schedule,
      nextFire,
      enabled,
    }),
  /** Run a task now; returns the chat the run happens in. */
  runScheduledTaskNow: (id: string) => invoke<string>('run_scheduled_task_now', { id }),
  scheduledTaskRuns: (id: string) =>
    invoke<Record<string, unknown>[]>('scheduled_task_runs', { id }),
  deleteScheduledTask: (id: string) => invoke<void>('delete_scheduled_task', { id }),
  setScheduledTaskEnabled: (id: string, enabled: boolean) =>
    invoke<void>('set_scheduled_task_enabled', { id, enabled }),
  /** What this session may read and write, for the working-directory pill's
      hover list. */
  listSessionAllowedDirs: (sessionId: string) =>
    invoke<SessionAllowedDirs>('list_session_allowed_dirs', { sessionId }),
  /** Withdraw one granted folder or attached file. */
  revokeSessionDir: (sessionId: string, path: string) =>
    invoke<void>('revoke_session_dir', { sessionId, path }),
  // Specialists — delegate agents the model calls mid-turn. Definitions live
  // in the daemon (`/api/specialists`), not in Kitty's config: the model
  // reaches the same rows through `call_specialist` without Kitty in the loop,
  // so a client-side copy would be a second source of truth for something
  // Kitty does not own.
  listSpecialists: () => invoke<Specialist[]>('list_specialists'),
  /** Create or edit. One call for both — the daemon keys on `name`. */
  saveSpecialist: (spec: SpecialistInput) => invoke<string>('save_specialist', { spec }),
  deleteSpecialist: (id: string) => invoke<void>('delete_specialist', { id }),
  /** Every tool name this app can reach, for the Specialists tool checklist. */
  listAvailableTools: () => invoke<string[]>('list_available_tools'),
  /** What has been delegated recently, and how it went. */
  listSpecialistRuns: () => invoke<SpecialistRun[]>('list_specialist_runs'),
  /** A session's transcript, for reading only. Deliberately not `loadSession`,
      which *replays* a session into the open chat window by emitting the same
      events a live turn does — right for resuming, catastrophic for peeking at
      a delegate from Settings. See `bigtiny::sessions::transcript`. */
  fetchSessionTranscript: (sessionId: string) =>
    invoke<TranscriptRow[]>('fetch_session_transcript', { sessionId }),
  // Error/warning log (Settings → Advanced) — captured server-side from
  // `tracing::warn!`/`error!` calls via `log_capture`'s in-memory ring buffer.
  listLogEntries: () => invoke<LogEntry[]>('list_log_entries'),
  clearLogEntries: () => invoke<void>('clear_log_entries'),
  /** Daemon-global pre-flight memory recall telemetry (Settings → Advanced). */
  getMemoryStats: () => invoke<MemoryStats>('get_memory_stats'),
  // Instant per-session mode toggle (Round-4)
  /** Export chats as ChatML (+ `.meta.json`). One chat and a `.chatml` path:
      written there; otherwise `dest` is a folder. `keep` ("Export from here")
      is the number of bubbles to include. Returns the paths written. */
  exportChatml: (sessionIds: string[], dest: string, keep?: number | null) =>
    invoke<string[]>('export_chatml', { sessionIds, keep: keep ?? null, dest }),
  /** Export config, custom themes, stored chats, and pathway beliefs as a .zip backup. */
  exportDataBackup: () => invoke<boolean>('export_data_backup'),
  /** Move a chat onto another card: a branch of it there (keepContext), or a
      fresh chat on it. The original is untouched. */
  branchToProvider: (sessionId: string, cwd: string, providerId: string, keepContext: boolean) =>
    invoke<SessionInfo>('branch_to_provider', { sessionId, cwd, providerId, keepContext }),
  /** Move chat folders from an earlier chats base into the current one. */
  moveChatFolders: (from: string) => invoke<number>('move_chat_folders', { from }),
  /** Follow a turn running in another chat (spectating a specialist). */
  attachSessionStream: (sessionId: string) =>
    invoke<boolean>('attach_session_stream', { sessionId }),
  forkSession: (sessionId: string, cwd: string, truncateFrom: number | null) =>
    invoke<SessionInfo>('fork_session', { sessionId, cwd, truncateFrom }),
  compactSession: (sessionId: string) =>
    invoke<{
      compacted: boolean;
      messages_compacted?: number;
      tokens_before?: number;
      tokens_after?: number;
      /** Why nothing was folded, when `compacted` is false. Present for every
          skip reason the daemon distinguishes — summarizer unreachable, lock
          held, nothing old enough — so the UI can stop rendering all of them
          as the same unhelpful line. */
      reason?: string;
      skip?: string;
    }>('compact_session', { sessionId }),
  /** A chat's totals: tokens, the share read from cache, cost. `null` when
      the engine doesn't report them. */
  chatUsage: (sessionId: string) => invoke<ChatUsage | null>('chat_usage', { sessionId }),
  setThinkingEffort: (sessionId: string, value: string) =>
    invoke<ThinkingEffort | null>('set_thinking_effort', { sessionId, value }),
  /** Re-derive a chat's effort control against the chat's own card — the
      picker appears/disappears/re-scopes when its card changes or a
      detection lands, without a reload. `null` when there is no control. */
  getThinkingEffort: (sessionId: string) =>
    invoke<ThinkingEffort | null>('get_thinking_effort', { sessionId }),
  /** The effort picker for a window with no chat yet, against the card its
      first chat will use (`providerId`, else the default card). */
  getCardEffort: (providerId: string | null) =>
    invoke<ThinkingEffort | null>('get_card_effort', { providerId }),
  /** Re-detect one card's reasoning levels. The old ladder stays until the
      new detection succeeds; listen for `provider://effort-detected`. */
  redetectEffort: (providerId: string) => invoke<void>('redetect_effort', { providerId }),
  /** Re-detect every card's reasoning levels. */
  redetectEffortAll: () => invoke<void>('redetect_effort_all'),
  readFileAny: (path: string) => invoke<FileAttachment>('read_file_any', { path, maxBytes: null }),
  /** Copies a file into a chat session's own working directory, so the
      model's own file tools can open it directly — used for chat-only mode
      attachments that can't be inlined as text (`.docx`, `.pdf`, …). Returns
      the copied file's own name (deduplicated against an existing file of
      the same name, if any). */
  copyFileIntoChatFolder: (sourcePath: string, cwd: string) =>
    invoke<string>('copy_file_into_chat_folder', { sourcePath, cwd }),
  writeFile: (path: string, content: string) => invoke<void>('write_file', { path, content }),
  /** Write `name` into a directory the user picked. Not a `writeFile` with a
      joined path: on Android the folder picker returns a tree URI, which has
      no join operation — a document has to be created inside it. See the Rust
      `write_file_in_dir`. */
  writeFileInDir: (dir: string, name: string, content: string) =>
    invoke<void>('write_file_in_dir', { dir, name, content }),
  inspectPaths: (paths: string[]) => invoke<PathInfo[]>('inspect_paths', { paths }),
  /** Make attached files openable by the model's file tools, copying any that
      sit outside the tool plugins' own reachable root into `cwd`. See the Rust
      `stage_attachments` for why that root is narrower than BigTiny's session
      sandbox, and why Android effectively never satisfies it. */
  stageAttachments: (paths: string[], cwd: string) =>
    invoke<StagedAttachment[]>('stage_attachments', { paths, cwd }),
  openPath: (path: string) => invoke<void>('open_path', { path }),
  /** Open an http(s) link in the OS default browser. Distinct from
      `openPath`, which cannot open a URL on Android at all — see the Rust
      `open_url`. */
  openUrl: (url: string) => invoke<void>('open_url', { url }),
  revealPath: (path: string) => invoke<void>('reveal_path', { path }),
  /** Save a copy of a file wherever the user picks. Resolves `false` if they
      cancelled the dialog. */
  downloadFile: (path: string) => invoke<boolean>('download_file', { path }),
  /** Save generated text through the same save-out path as `downloadFile`.
      `false` means the user cancelled. */
  downloadText: (name: string, content: string) =>
    invoke<boolean>('download_text', { name, content }),
  /** Pack a directory as a Stored ZIP and save it via dialog. */
  downloadDirectoryZip: (path: string) => invoke<boolean>('download_directory_zip', { path }),
  shareFile: (path: string) => invoke<void>('share_file', { path }),
  shareText: (text: string, title?: string | null) =>
    invoke<void>('share_text', { text, title: title ?? null }),
  capturePhoto: () => invoke<string | null>('capture_photo'),
  pickMedia: () => invoke<string[]>('pick_media'),
  startVoiceInput: () => invoke<string | null>('start_voice_input'),
  speakText: (text: string) => invoke<void>('speak_text', { text }),
  stopSpeaking: () => invoke<void>('stop_speaking'),
  listDirectory: (path: string) => invoke<FileEntry[]>('list_directory', { path }),
  /** Recursive per-top-level-entry signature of an `outputs` folder, for the
      turn before/after diff (any nested or sub-second edit counts). See the Rust
      `outputs_snapshot`. */
  outputsSnapshot: (path: string) => invoke<OutputSnapshotEntry[]>('outputs_snapshot', { path }),
  // Providers
  /** The user's model list: every checked model as a card, ranked. */
  listProviders: () => invoke<ProviderView[]>('list_providers'),
  /** Answer this window's right-click: the native item picked, or null. */
  contextMenuChoose: (commandId: number | null) =>
    invoke<void>('context_menu_choose', { commandId }),
  /** The providers themselves, each with its ranked model list. */
  listProviderAccounts: () => invoke<ProviderAccountView[]>('list_provider_accounts'),
  getDebatePanel: () => invoke<DebateSeat[]>('get_debate_panel'),
  /** The model the memory engines learn with. */
  getMemoryLearningModel: () => invoke<LearningModelSetting>('get_memory_learning_model'),
  /** Save it, sync its card and relay it to the engine; returns it as saved. */
  setMemoryLearningModel: (choice: LearningModelSetting) =>
    invoke<LearningModelSetting>('set_memory_learning_model', { choice }),
  /** Saves the panel and syncs its seats to the engine; returns it as saved. */
  setDebatePanel: (seats: DebateSeat[]) => invoke<DebateSeat[]>('set_debate_panel', { seats }),
  /** Describe and rank a provider form's model list against the catalog. */
  describeProviderModels: (profile: ProviderProfile) =>
    invoke<ModelInfo[]>('describe_provider_models', { profile }),
  /** Model servers answering on this computer's default ports. */
  scanLocalServers: () => invoke<LocalServer[]>('scan_local_servers'),
  /** The model a provider suggests (the default-model pick), or null. */
  suggestProviderModel: (profile: ProviderProfile) =>
    invoke<string | null>('suggest_provider_model', { profile }),
  upsertProvider: (profile: ProviderProfile, secret: string | null, autoCreateSetups?: boolean) =>
    invoke<ProviderProfile>('upsert_provider', {
      profile,
      secret,
      autoCreateSetups: autoCreateSetups ?? null,
    }),
  /** Returns the default model's card afterwards (another model takes over
      if the default was one of this provider's). */
  deleteProvider: (id: string) => invoke<string | null>('delete_provider', { id }),
  /** Create or update a setup; returns it as saved. */
  upsertSetup: (setup: Setup) => invoke<Setup>('upsert_setup', { setup }),
  /** Delete a setup; returns the default setup's id afterwards. */
  deleteSetup: (id: string) => invoke<string | null>('delete_setup', { id }),
  /** Put the setups in this order (every model menu's order). */
  reorderSetups: (ids: string[]) => invoke<void>('reorder_setups', { ids }),
  /** The thinking levels a provider's model offers, for the setup editor;
      detected now if they never were. `null`: no control, or unknown. */
  getModelEffort: (providerId: string, model: string) =>
    invoke<ThinkingEffort | null>('get_model_effort', { providerId, model }),
  activateProvider: (id: string | null, sessionId?: string | null) =>
    invoke<void>('activate_provider', { id, sessionId: sessionId ?? null }),
  setSessionProvider: (sessionId: string, providerId: string, model?: string | null) =>
    invoke<void>('set_session_provider', { sessionId, providerId, model: model ?? null }),
  testActiveProviderConnection: () => invoke<void>('test_active_provider_connection'),
  testProviderConnection: (id: string) => invoke<void>('test_provider_connection', { id }),
  /** Test a card as edited in the form, with the typed key (or the saved one
      when blank). */
  testProviderDraft: (profile: ProviderProfile, secret: string | null) =>
    invoke<void>('test_provider_draft', { profile, secret }),
  // Approvals (every chat, on screen or not)
  listPendingApprovals: () => invoke<PendingApproval[]>('list_pending_approvals'),
  /** `message`: the user's own words for the model, required with
      `revise` (what to change), optional with `reject` (why). */
  answerApproval: (
    actionId: string,
    decision: 'allow' | 'always_allow' | 'reject' | 'revise',
    message?: string
  ) => invoke<void>('answer_approval', { actionId, decision, message: message ?? null }),
  /** The engine's cartridge commands (`/critique`, `/deepresearch`, ...). */
  listCartridges: () => invoke<CartridgeInfo[]>('list_cartridges'),
  /** Start a cartridge run in a chat. Attached files are read to text by
      the backend; `variant` skips the engine's choice. */
  startCartridge: (
    sessionId: string,
    args: {
      command: string;
      text: string;
      documents?: { label: string; content: string; pinned?: boolean }[];
      attached_paths?: string[];
      variant?: string | null;
    }
  ) => invoke<CartridgeRun>('start_cartridge', { sessionId, args }),
  /** Run an earlier run again, as `variant` or as it ran. */
  rerunCartridge: (runId: string, variant?: string | null) =>
    invoke<CartridgeRun>('rerun_cartridge', { runId, variant: variant ?? null }),
  /** A chat's cartridge runs, newest first. */
  listCartridgeRuns: (sessionId: string) =>
    invoke<CartridgeRun[]>('list_cartridge_runs', { sessionId }),
  cancelCartridgeRun: (runId: string) => invoke<CartridgeRun>('cancel_cartridge_run', { runId }),
  /** A tidy chat's candidates and which the model may read. */
  getTidy: (sessionId: string) => invoke<TidyState>('get_tidy', { sessionId }),
  /** Let the model read these candidates; the proposal goes back to it. */
  tidyAllowReading: (sessionId: string, actionId: string, refs: string[]) =>
    invoke<void>('tidy_allow_reading', { sessionId, actionId, refs }),
  /** A proposed scheduled task, checked (`bigtiny::schedule::plan_view`). */
  previewSchedule: (args: unknown) => invoke<SchedulePlanView>('preview_schedule', { args }),
  /** Save the proposed task and answer its approval; `runNow` also starts a
      test run at once. */
  scheduleApply: (
    sessionId: string,
    actionId: string,
    providerId: string | null,
    folder: string | null,
    runNow = false
  ) =>
    invoke<ScheduleSaved>('schedule_apply', {
      sessionId,
      actionId,
      providerId,
      folder,
      runNow,
    }),
  /** A proposed change to an existing task, checked against it. */
  previewScheduleChange: (args: unknown) =>
    invoke<ScheduleChangeView>('preview_schedule_change', { args }),
  /** Make the proposed change and answer its approval; what was done. */
  scheduleChangeApply: (sessionId: string, actionId: string) =>
    invoke<string>('schedule_change_apply', { sessionId, actionId }),
  // `/ssh` and Settings → Remote hosts (`commands::ssh`).
  sshOverview: () => invoke<SshOverview>('ssh_overview'),
  sshAddExistingHost: (alias: string) => invoke<void>('ssh_add_existing_host', { alias }),
  sshRemoveHost: (alias: string) => invoke<void>('ssh_remove_host', { alias }),
  sshSetSudo: (alias: string, sudo: SudoMode) => invoke<void>('ssh_set_sudo', { alias, sudo }),
  sshTestHost: (alias: string) => invoke<HostFacts>('ssh_test_host', { alias }),
  sshCreateKey: () => invoke<SshKeyStatus>('ssh_create_key'),
  sshScanHost: (host: string, port: number) =>
    invoke<SshScanResult>('ssh_scan_host', { host, port }),
  sshTrustHost: (host: string, port: number) => invoke<void>('ssh_trust_host', { host, port }),
  /** Opens a console window where SSH asks for the server password itself. */
  sshOpenInstallWindow: (host: string, port: number, user: string) =>
    invoke<void>('ssh_open_install_window', { host, port, user }),
  sshAddHost: (alias: string, host: string, user: string, port: number) =>
    invoke<void>('ssh_add_host', { alias, host, user, port }),
  previewSshPlan: (args: unknown) => invoke<SshPlanView>('preview_ssh_plan', { args }),
  previewSshScript: (sessionId: string, args: unknown) =>
    invoke<SshScriptView>('preview_ssh_script', { sessionId, args }),
  /** Run an `ssh_inspect` command the user approved, and answer its call. */
  sshInspectApply: (sessionId: string, actionId: string) =>
    invoke<SshOutcome>('ssh_inspect_apply', { sessionId, actionId }),
  /** Upload and run an approved script, and answer its call. Resolves when it
      has finished; its output streams meanwhile (`onSshOutput`). */
  sshScriptApply: (sessionId: string, actionId: string, password: string | null) =>
    invoke<SshOutcome>('ssh_script_apply', { sessionId, actionId, password }),
  sshScriptStop: (actionId: string) => invoke<boolean>('ssh_script_stop', { actionId }),
  /** What a pending script's files would change on the server. */
  sshScriptDiffs: (sessionId: string, actionId: string) =>
    invoke<FileDiff[]>('ssh_script_diffs', { sessionId, actionId }),
  /** Delete these candidates' chats permanently, then the tidy chat. */
  tidyApply: (sessionId: string, actionId: string, refs: string[]) =>
    invoke<{ deleted: number; failed: number }>('tidy_apply', { sessionId, actionId, refs }),
  listAllowRules: () => invoke<AllowRule[]>('list_allow_rules'),
  /** The whole output of a tool call whose card was truncated. */
  fetchFullToolResult: (sessionId: string, toolCallId: string) =>
    invoke<string>('fetch_full_tool_result', { sessionId, toolCallId }),
  revokeAllowRule: (id: number) => invoke<void>('revoke_allow_rule', { id }),
  /** The card new chats start on (Settings). */
  setDefaultProvider: (id: string) => invoke<void>('set_default_provider', { id }),
  /** One chat's card (the badge, on a chat with no messages). */
  setChatProvider: (sessionId: string, id: string) =>
    invoke<void>('set_chat_provider', { sessionId, id }),
  // Local models (GGUFs on disk)
  listLocalModels: () => invoke<LocalModel[]>('list_local_models'),
  /** `null` when the daemon isn't up — Settings can be open before the stack
      is ready, and that's a state to render, not an error to raise. */
  getModelsDiskFree: () => invoke<number | null>('get_models_disk_free'),
  getEngineRestartState: () => invoke<EngineRestartState>('get_engine_restart_state'),
  deleteLocalModel: (id: string) => invoke<void>('delete_local_model', { id }),
  /** `token` is an optional HuggingFace access token for a gated repo (the
      Gemma-licensed EmbeddingGemma). It is forwarded for this one download and
      never stored — the Rust side keeps it out of logs and the resume sidecar. */
  /** Downloads running now, with their latest progress. */
  listDownloads: () => invoke<DownloadProgress[]>('list_downloads'),
  /** Stop a download; its fragment stays so it can resume. */
  cancelDownload: (id: string) => invoke<void>('cancel_download', { id }),
  listPartialDownloads: () =>
    invoke<{ file: string; size_bytes: number }[]>('list_partial_downloads'),
  deletePartialDownload: (file: string) => invoke<void>('delete_partial_download', { file }),
  getSummarizerStatus: () =>
    invoke<{
      source: 'local' | 'chat' | 'provider';
      model: string;
      model_installed: boolean;
      /** The local model file in use (the current one, or a previous one until
          that is downloaded). */
      local_file: string | null;
      /** The previous model still in use, by name, until the current one is
          downloaded. */
      using_legacy: string | null;
      /** Previous models still on disk though no longer used. */
      removable: { file: string; label: string; size_bytes: number }[];
      effective: 'local' | 'chat' | 'provider';
    }>('get_summarizer_status'),
  /** What this computer's summarizer last ran on; null before its first run. */
  getSummarizerRun: () => invoke<SummarizerRun | null>('get_summarizer_run'),
  /** Which model chat compaction and titles run on. */
  getSummarizerModel: () => invoke<SummarizerModelSetting>('get_summarizer_model'),
  setSummarizerModel: (choice: SummarizerModelSetting) =>
    invoke<SummarizerModelSetting>('set_summarizer_model', { choice }),
  downloadModel: (repo: string, file: string, rev?: string, downloadId?: string, token?: string) =>
    invoke<string>('download_model', {
      repo,
      file,
      rev: rev ?? null,
      downloadId: downloadId ?? null,
      token: token ?? null,
    }),
  openrouterContextLength: (model: string) =>
    invoke<number | null>('openrouter_context_length', { model }),
  /** Live `/api/show` lookup against a remote Ollama server. `null` when the
      server doesn't report it — the field stays manually editable. */
  ollamaContextLength: (baseUrl: string, model: string) =>
    invoke<number | null>('ollama_context_length', { baseUrl, model }),
  /** Best-effort `/props` then `/v1/models` lookup against a custom_openai
      server (release-fixes item 15). `null` when neither shape is
      recognized — the field stays manually editable. */
  customOpenaiContextLength: (baseUrl: string, model: string) =>
    invoke<number | null>('custom_openai_context_length', { baseUrl, model }),
  openrouterCredits: (providerId: string) =>
    invoke<OpenRouterCredits>('openrouter_credits', { providerId }),
  /** Check a provider's key and list the model ids it offers. `secret` is
      the raw form value; when blank, a saved provider's stored key is used. */
  discoverProviderModels: (
    providerType: string,
    baseUrl: string,
    providerId: string | null,
    secret: string | null
  ) =>
    invoke<string[]>('discover_provider_models', {
      providerType,
      baseUrl,
      providerId,
      secret,
    }),
  // MCP servers — daemon-global, live over REST (BigTiny; no restart needed
  // to add/edit/delete/toggle).
  listMcpServers: () => invoke<McpServer[]>('list_mcp_servers'),
  /** Add a server. `levels` (provider id → level) says who may use it, and
      holds before its tools are offered to anyone. */
  addMcpServer: (spec: McpServerSpec, levels: Record<string, AccessLevel>) =>
    invoke<string>('add_mcp_server', { spec, levels }),
  /** Set who may use a server. Providers not named keep their level. */
  setMcpServerAccess: (id: string, levels: Record<string, AccessLevel>) =>
    invoke<void>('set_mcp_server_access', { id, levels }),
  /** The capabilities, suggested levels and MCP servers to choose among. */
  getAccessOptions: () => invoke<AccessOptions>('get_access_options'),
  /** Settings → Google. No token or client secret ever comes back. */
  googleOverview: () => invoke<GoogleOverview>('google_overview'),
  setGoogleEnabled: (enabled: boolean) => invoke<void>('set_google_enabled', { enabled }),
  /** Let the user pick the client file from Google; its name, never its text. */
  googlePickClientFile: () => invoke<string | null>('google_pick_client_file'),
  googleDeleteClientFile: () => invoke<void>('google_delete_client_file'),
  /** Opens Google's page in the browser and resolves with the account's id
      once the user is done. */
  googleSignIn: (request: GoogleSignIn) => invoke<string>('google_sign_in', { request }),
  /** Google's page for the sign-in under way, once more. */
  googleReopenSignIn: () => invoke<void>('google_reopen_sign_in'),
  googleCancelSignIn: () => invoke<void>('google_cancel_sign_in'),
  googleRenameAccount: (id: string, name: string) =>
    invoke<void>('google_rename_account', { id, name }),
  googleCheckAccount: (id: string) => invoke<GoogleProblem[]>('google_check_account', { id }),
  /** `false` when Google did not confirm that Kitty's access ended. */
  googleRemoveAccount: (id: string) => invoke<boolean>('google_remove_account', { id }),
  /** Set which providers may use an account, by provider id. */
  setGoogleAccountAccess: (id: string, levels: Record<string, AccessLevel>) =>
    invoke<void>('set_google_account_access', { id, levels }),
  /** Whether a chat holds something from Google that `providerId`'s models
      are not allowed to read. */
  googleStaysBehind: (sessionId: string, providerId: string) =>
    invoke<boolean>('google_stays_behind', { sessionId, providerId }),
  /** The accounts a chat's provider may use; none while Google is off. */
  googleChatAccounts: (sessionId: string) =>
    invoke<GoogleChatAccount[]>('google_chat_accounts', { sessionId }),
  /** Keep a chat to these accounts; `null` for all its provider may use. */
  setGoogleChatAccounts: (sessionId: string, only: string[] | null) =>
    invoke<void>('set_google_chat_accounts', { sessionId, only }),
  updateMcpServer: (id: string, patch: McpServerPatch) =>
    invoke<McpServer>('update_mcp_server', { id, patch }),
  deleteMcpServer: (id: string) => invoke<void>('delete_mcp_server', { id }),
  setMcpServerEnabled: (id: string, enabled: boolean) =>
    invoke<McpServer>('set_mcp_server_enabled', { id, enabled }),
  connectMcpServer: (id: string) => invoke<void>('connect_mcp_server', { id }),
  // Bundled sandboxed-WebAssembly math/Python MCP server (kitty-wasm), the
  // Rust replacement for the retired wasm-math-mcp — on by default, no
  // credentials, same self-healing registration pattern as kitty-tools.
  getKittyWasmEnabled: () => invoke<boolean>('get_kitty_wasm_enabled'),
  setKittyWasmEnabled: (enabled: boolean) => invoke<void>('set_kitty_wasm_enabled', { enabled }),
  // Whether the accessible tables/SVG diagrams tools are advertised by the
  // combined kitty-tools server (its results render inline in chat) —
  // on by default, no credentials. Toggling this alone doesn't restart a
  // separate process; it flips an env var on kitty-tools's registration.
  getVisualizationsEnabled: () => invoke<boolean>('get_visualizations_enabled'),
  setVisualizationsEnabled: (enabled: boolean) =>
    invoke<void>('set_visualizations_enabled', { enabled }),
  // Bundled Rust MCP server hosting shell/workspace/file/word/cache/
  // scratchpad/Excel/PDF tools (the retired replacement-mcp's full surface),
  // plus the visualizations gated by their own flag — on by default, no
  // credentials, same self-healing registration pattern. Web search does
  // NOT live here — see getKittyWebEnabled/getBraveMcpSearchStatus.
  getKittyToolsEnabled: () => invoke<boolean>('get_kitty_tools_enabled'),
  setKittyToolsEnabled: (enabled: boolean) => invoke<void>('set_kitty_tools_enabled', { enabled }),
  getBaconMcpStatus: () => invoke<BaconMcpStatus>('get_bacon_mcp_status'),
  setBaconMcpEnabled: (enabled: boolean, path: string | null) =>
    invoke<void>('set_bacon_mcp_enabled', { enabled, path }),
  // Global master switch for delegation (specialists). Off unregisters the
  // in-process specialists MCP server, so the model is never offered
  // call_specialist/await_specialists/list_specialists (re-synced live).
  getSpecialistsEnabled: () => invoke<boolean>('get_specialists_enabled'),
  setSpecialistsEnabled: (enabled: boolean) => invoke<void>('set_specialists_enabled', { enabled }),
  // Bundled Rust web search/scrape MCP server (kitty-web) — the Rust
  // replacement for the retired Python kitty-docs-web; on by default, no
  // credentials. Hosts the merged, count-tiered
  // lean_web_search/lean_web_search_read_chunk and lean_web_scrape
  // (Firecrawl's key-free search always works; Brave and a Firecrawl key are
  // controlled separately below).
  getKittyWebEnabled: () => invoke<boolean>('get_kitty_web_enabled'),
  setKittyWebEnabled: (enabled: boolean) => invoke<void>('set_kitty_web_enabled', { enabled }),
  // Brave search preference on the kitty-web server — off by default,
  // requires an API key. Does not gate whether lean_web_search exists (it
  // always does); only whether it prefers Brave over Firecrawl. Disabling
  // always wipes the stored key server-side, so re-enabling always goes
  // through setBraveMcpSearchApiKey, never a plain enabled toggle.
  getBraveMcpSearchStatus: () =>
    invoke<{ enabled: boolean; configured: boolean }>('get_brave_mcp_search_status'),
  setBraveMcpSearchApiKey: (apiKey: string) =>
    invoke<void>('set_brave_mcp_search_api_key', { apiKey }),
  setBraveMcpSearchEnabled: (enabled: boolean) =>
    invoke<void>('set_brave_mcp_search_enabled', { enabled }),
  // The user's own Firecrawl key, same contract as Brave's: off means
  // Firecrawl's key-free search (5 results a call, a daily cap per address).
  getFirecrawlSearchStatus: () =>
    invoke<{ enabled: boolean; configured: boolean }>('get_firecrawl_search_status'),
  setFirecrawlSearchApiKey: (apiKey: string) =>
    invoke<void>('set_firecrawl_search_api_key', { apiKey }),
  setFirecrawlSearchEnabled: (enabled: boolean) =>
    invoke<void>('set_firecrawl_search_enabled', { enabled }),
  // The user's contact (an email or a web address) that kitty-web sends
  // Wikipedia, which then allows 200 searches a minute instead of 10. Not a
  // secret. Setting it returns what was saved; empty clears it.
  getWebContact: () => invoke<string>('get_web_contact'),
  setWebContact: (contact: string) => invoke<string>('set_web_contact', { contact }),
  // Decision model (Settings → Helper Models). Saved through its own command
  // rather than patchConfig, because saving also re-syncs the engine's
  // per-app copy and kitty-web's row.
  getDeciderSettings: () => invoke<DeciderSettings>('get_decider_settings'),
  /** Whether an API key is stored (keychain) for the [main, backup] models. */
  getDeciderKeySet: () => invoke<[boolean, boolean]>('get_decider_key_set'),
  /** Save settings. `apiKey`/`secondaryApiKey`: `undefined` leaves the stored
      key unchanged, `''` clears it, a value sets it (kept in the OS keychain). */
  setDeciderSettings: (settings: DeciderSettings, apiKey?: string, secondaryApiKey?: string) =>
    invoke<DeciderSettings>('set_decider_settings', {
      settings,
      apiKey: apiKey ?? null,
      secondaryApiKey: secondaryApiKey ?? null,
    }),
  /** Turn memory-intake chunking on/off (paragraph_screen.batch_size). */
  setDeciderChunking: (on: boolean) => invoke<void>('set_decider_chunking', { on }),
  testDecider: (dialect: string, url: string, apiKey?: string, model?: string) =>
    invoke<DeciderProbe>('test_decider', {
      dialect,
      url,
      apiKey: apiKey ?? null,
      model: model ?? null,
    }),
  getDeciderStats: () =>
    invoke<{ features: Partial<Record<DeciderFeature, DeciderFeatureStats>> }>('get_decider_stats'),
  getDeciderDefaults: () => invoke<DeciderDefaults>('get_decider_defaults'),
  // Overnight learning (Settings → Memorabilia).
  getOvernight: () => invoke<OvernightView>('get_overnight'),
  setOvernight: (settings: OvernightSettings) =>
    invoke<OvernightSettings>('set_overnight', { settings }),
  runOvernightNow: () => invoke<void>('run_overnight_now'),
  /** Writes the newest screened paragraphs as JSONL for labelling; returns
      how many lines. */
  saveScreenLog: (path: string, limit?: number, includePrefiltered?: boolean) =>
    invoke<number>('save_screen_log', { path, limit, includePrefiltered }),
  /** The `route://goto` target this hub should navigate to on mount, if the
      call that created it also routed it somewhere. Consumed on read — see
      `commands::get_route_target`. */
  getRouteTarget: () => invoke<unknown>('get_route_target'),
  // Theming
  listThemes: () => invoke<{ builtins: string[]; user: string[] }>('list_themes'),
  readUserTheme: (name: string) => invoke<string>('read_user_theme', { name }),
  importUserTheme: () => invoke<string | null>('import_user_theme'),
  openThemesFolder: () => invoke<void>('open_themes_folder'),
  // Wizard / setup
  validateSetup: () => invoke<SetupValidation>('validate_setup'),
  openWizard: (mode?: 'setup' | 'repair') => invoke<void>('open_wizard', { mode: mode ?? 'setup' }),
  completeSetup: () => invoke<void>('complete_setup'),
  getAutostart: () => invoke<boolean>('get_autostart'),
  setAutostart: (enabled: boolean) => invoke<void>('set_autostart', { enabled }),
  // Behavioral-memory engine (`plugins/adaptive-pathway_rust`, linked
  // in-process into BigTiny — see `src-tauri/src/commands/adaptive_pathway.rs`).
  getAdaptivePathwayMcpStatus: () =>
    invoke<AdaptivePathwayMcpStatus | null>('get_adaptive_pathway_mcp_status'),
  setAdaptivePathwayEnabled: (enabled: boolean) =>
    invoke<void>('set_adaptive_pathway_enabled', { enabled }),
  /** Every belief currently held (Settings belief browser). */
  getPathwayBeliefs: () =>
    invoke<{ beliefs: PathwayBelief[]; count: number }>('get_pathway_beliefs'),
  /** Belief counts by layer, plus embedding-migration progress. */
  getPathwayStats: () => invoke<PathwayStats>('get_pathway_stats'),
  /** Belief browser's delete action — suppresses + tombstones, not a bare row delete. */
  deletePathwayBelief: (beliefId: string) =>
    invoke<{ id: string; dropped?: string; error?: string }>('delete_pathway_belief', { beliefId }),
  /** The incognito toggle for one session. */
  setPathwaySessionPaused: (sessionId: string, paused: boolean) =>
    invoke<{ session_id: string; paused: boolean }>('set_pathway_session_paused', {
      sessionId,
      paused,
    }),
  /** Check &, if corrupt, rebuild the belief-graph DB (Graph Health). */
  recoverPathwayDb: () => invoke<DbRecoverReport>('recover_pathway_db'),
  /** Erase every belief (after a typed confirmation in the UI). */
  eraseAllBeliefs: () => invoke<void>('erase_all_beliefs'),

  // Declarative factual-memory engine (`plugins/memorabilia_rust`, linked
  // in-process into BigTiny — see `src-tauri/src/commands/memorabilia.rs`).
  getMemorabiliaMcpStatus: () => invoke<MemorabiliaMcpStatus | null>('get_memorabilia_mcp_status'),
  setMemorabiliaEnabled: (enabled: boolean) => invoke<void>('set_memorabilia_enabled', { enabled }),
  /** Active memory items (Settings fact browser). */
  getMemorabiliaItems: () =>
    invoke<{ items: MemorabiliaItem[]; count: number }>('get_memorabilia_items'),
  /** Counts for the health readout. */
  getMemorabiliaStats: () => invoke<MemorabiliaStats>('get_memorabilia_stats'),
  /** Fact browser's delete action — suppresses + tombstones, not a bare row delete. */
  deleteMemorabiliaItem: (itemId: string) =>
    invoke<{ id: string; dropped?: number; error?: string }>('delete_memorabilia_item', {
      itemId,
    }),
  /** Erase every remembered fact (after a typed confirmation in the UI). */
  eraseAllFacts: () => invoke<void>('erase_all_facts'),
  /** The factual-memory half of the unified per-session incognito control. */
  setMemorabiliaSessionPaused: (sessionId: string, paused: boolean) =>
    invoke<{ session_id: string; paused: boolean }>('set_memorabilia_session_paused', {
      sessionId,
      paused,
    }),
  /** Check &, if corrupt, rebuild the factual-memory DB (Memorabilia Health). */
  recoverMemorabiliaDb: () => invoke<DbRecoverReport>('recover_memorabilia_db'),
  /** Memory stored under an earlier embedding model; null when memorabilia is off. */
  getMemoryMigration: () => invoke<MemoryMigration | null>('get_memory_migration'),
  /** Move that memory into the current model now, in the background. */
  startMemoryMigration: () =>
    invoke<{ started: boolean; status: MemoryMigration }>('start_memory_migration'),
  /** Sync Android status/nav bar icon contrast with Kitty's active theme. */
  setSystemBarsAppearance: (light: boolean) =>
    invoke<void>('set_system_bars_appearance', { light }),
  /** Read Android system accessibility font scale (`1.0` on desktop). */
  getFontScale: () => invoke<number>('get_font_scale'),
};

/** `GET /api/memorabilia/migration`: memory the current embedding model
    cannot reach until it is embedded again. */
export interface MemoryMigration {
  live_space: string;
  chunks_pending: number;
  claims_pending: number;
  needed: boolean;
  running: boolean;
  migrated: number;
  started_with: number;
  estimate_seconds: number | null;
  last_error: string | null;
}

/** Result of a plugin-DB recovery (`recover_pathway_db`/`recover_memorabilia_db`).
 *  Mirrors the daemon's `RecoverReport` (see `plugins/db_recover.rs`). */
export interface DbRecoverReport {
  /** Whether the DB is `PRAGMA integrity_check` clean after the operation. */
  integrity_ok: boolean;
  /** Whether a rebuild happened (false = it was already healthy). */
  rebuilt: boolean;
  /** Rows salvaged per table when rebuilt. */
  salvaged: Record<string, number>;
  /** Path of the pre-rebuild backup, when one was taken. */
  backup: string | null;
  /** Set when the file is sound but the engine still fails to open. */
  open_error: string | null;
  /** The file is corrupt; it is rebuilt when the backend next starts. */
  restart_required: boolean;
}

/** Native folder picker (default context folder, etc.). Returns null if cancelled. */
export async function pickFolder(): Promise<string | null> {
  const res = await openDialog({ directory: true, multiple: false });
  return typeof res === 'string' ? res : null;
}

/** Native multi-file picker for the composer's attach button (Round-5). No type
    filter — any file can be attached, same as OS drag-drop. Returns the picked
    absolute paths (empty if cancelled) so callers can feed them straight into
    the existing `inspectPaths` → `addDroppedPaths` pipeline. */
export async function pickFiles(): Promise<string[]> {
  const res = await openDialog({ multiple: true, directory: false });
  if (res == null) return [];
  return Array.isArray(res) ? res : [res];
}

/** Native save-file dialog; a ChatML export unless another filter is given.
    Returns null if cancelled. */
export async function pickSavePath(
  defaultName: string,
  filter: { name: string; extensions: string[] } = { name: 'ChatML', extensions: ['chatml'] }
): Promise<string | null> {
  const res = await saveDialog({ defaultPath: defaultName, filters: [filter] });
  return res ?? null;
}

/** Subscribe to stack status changes. Returns an unlisten fn. */
export function onStackStatus(cb: (payload: StackStatusPayload) => void): Promise<UnlistenFn> {
  return listen<StackStatusPayload>('stack://status', (e) => cb(e.payload));
}

/** Subscribe to startup-phase changes. Returns an unlisten fn. */
export function onStartupPhase(cb: (payload: StartupPhasePayload) => void): Promise<UnlistenFn> {
  return listen<StartupPhasePayload>('stack://startup-phase', (e) => cb(e.payload));
}

/** Embedding-model readiness changes (downloading/present/missing) for the
    pathway engine's shared embedding model — see `EmbeddingModelStatus`. */
export const onAdaptivePathwayEmbeddingStatus = (
  cb: (payload: AdaptivePathwayEmbeddingStatusPayload) => void
) =>
  listen<AdaptivePathwayEmbeddingStatusPayload>('adaptive_pathway://embedding_status', (e) =>
    cb(e.payload)
  );

// --- Chat event subscriptions (Phase 2) ---
export const onMessageDelta = (cb: (e: TextDeltaEvent) => void) =>
  listen<TextDeltaEvent>('chat://message-delta', (e) => cb(e.payload));
export const onReasoningDelta = (cb: (e: TextDeltaEvent) => void) =>
  listen<TextDeltaEvent>('chat://reasoning-delta', (e) => cb(e.payload));
export const onToolCall = (cb: (e: ToolCallEvent) => void) =>
  listen<ToolCallEvent>('chat://tool-call', (e) => cb(e.payload));
export const onMemoryRecall = (cb: (e: MemoryRecallEvent) => void) =>
  listen<MemoryRecallEvent>('chat://memory-recall', (e) => cb(e.payload));
export const onSessionTitle = (cb: (e: SessionTitleEvent) => void) =>
  listen<SessionTitleEvent>('chat://session-title', (e) => cb(e.payload));
export const onComplete = (cb: (e: CompleteEvent) => void) =>
  listen<CompleteEvent>('chat://complete', (e) => cb(e.payload));
export const onChatError = (cb: (e: ChatErrorEvent) => void) =>
  listen<ChatErrorEvent>('chat://error', (e) => cb(e.payload));
export const onCompaction = (cb: (e: CompactionEvent) => void) =>
  listen<CompactionEvent>('chat://compaction', (e) => cb(e.payload));

/** The wrap-up valve fired: BigTiny withdrew this turn's tools because the
    model was close to its context limit, so the turn ended with whatever the
    model could say rather than running into a provider-side context error.
    Surfaced as a banner — see `chatStore`'s listener. */
export const onContextBudget = (cb: (e: { session_id: string; message: string }) => void) =>
  listen<{ session_id: string; message: string }>('chat://context-budget', (e) => cb(e.payload));

/** A specialist this turn delegated to changed state. Carries the delegate's
    own session id, so the transcript it produced stays reachable when its
    structured report was not enough. */
export const onSubagentStatus = (cb: (e: SubagentStatusEvent) => void) =>
  listen<SubagentStatusEvent>('chat://subagent-status', (e) => cb(e.payload));

export const onUserMessage = (cb: (e: UserMessageEvent) => void) =>
  listen<UserMessageEvent>('chat://user-message', (e) => cb(e.payload));
/** A replayed "Regenerate": the preceding answer was superseded. */
export const onSuperseded = (cb: (e: { session_id: string }) => void) =>
  listen<{ session_id: string }>('chat://superseded', (e) => cb(e.payload));

/** OS file/folder drop onto this window → absolute paths. */
export function onFileDrop(cb: (paths: string[]) => void): Promise<UnlistenFn> {
  return getCurrentWebview().onDragDropEvent((e) => {
    if (e.payload.type === 'drop') cb(e.payload.paths);
  });
}

export const onModelProgress = (cb: (e: DownloadProgress) => void) =>
  listen<DownloadProgress>('models://progress', (e) => cb(e.payload));

export const onModelsChanged = (cb: () => void) => listen('models://changed', () => cb());

export const onEngineRestartState = (cb: (e: EngineRestartState) => void) =>
  listen<EngineRestartState>('engine://restart-state', (e) => cb(e.payload));

export const onMemoryStatus = (cb: (s: MemoryStatus) => void) =>
  listen<MemoryStatus>('memory://status', (e) => cb(e.payload));

export const onPendingApproval = (cb: (a: PendingApproval) => void) =>
  listen<PendingApproval>('approval://needed', (e) => cb(e.payload));

export const onHotkeyFailed = (cb: (e: { errors: string[] }) => void) =>
  listen<{ errors: string[] }>('hotkey://failed', (e) => cb(e.payload));

export const onChatNotice = (cb: (e: ChatNoticeEvent) => void) =>
  listen<ChatNoticeEvent>('chat://notice', (e) => cb(e.payload));

/** A cartridge run moved on (`cartridge_progress` from the engine). */
export interface CartridgeProgressEvent {
  run_id: string;
  session_id: string | null;
  status: string;
  run: CartridgeRun | null;
}
export const onCartridgeProgress = (cb: (e: CartridgeProgressEvent) => void) =>
  listen<CartridgeProgressEvent>('cartridge://progress', (e) => cb(e.payload));

/** A tidy finished: its chats and the tidy chat itself are gone. */
export const onTidyDone = (
  cb: (e: { session_id: string; deleted: number; failed: number }) => void
) =>
  listen<{ session_id: string; deleted: number; failed: number }>('tidy://done', (e) =>
    cb(e.payload)
  );

export const onApprovalResolved = (
  cb: (e: { action_id: string; session_id: string | null; timed_out: boolean }) => void
) =>
  listen<{ action_id: string; session_id: string | null; timed_out: boolean }>(
    'approval://resolved',
    (e) => cb(e.payload)
  );

/** Hub navigation (docs/ANDROID.md §8.1). Replaces the old
    `settings://navigate` and `wizard://navigate` events, which existed to
    steer two windows that are now routes. Emitted with `emit_to` at one
    window, so a payload arriving here is addressed to *this* hub. */
export const onRouteGoto = (cb: (payload: unknown) => void) =>
  listen<unknown>('route://goto', (e) => cb(e.payload));

export const onThemeChanged = (cb: () => void) => listen('theme://changed', () => cb());

/** Any config write, from any window or command: re-read with `getConfig`. */
export const onConfigChanged = (cb: () => void) => listen('config://changed', () => cb());

/** Clipboard-to-Kitty hotkey/tray item (Round-4): the overlay is already
    shown by the time this fires; payload is whichever the clipboard held. */
export type ClipboardAttachEvent =
  { kind: 'text'; text: string } | { kind: 'image'; mime: string; data_url: string };
export const onClipboardAttach = (cb: (e: ClipboardAttachEvent) => void) =>
  listen<ClipboardAttachEvent>('clipboard://attach', (e) => cb(e.payload));

/** A new session was created in *any* window (Round-4 item 6) — overlay and
    main each own an independent store, so this is how one tells the other
    its session list/recents dropdown is stale. */
export const onSessionCreated = (cb: () => void) => listen('session://created', () => cb());

/** A chat renamed in any window (or titled as a branch). */
export const onSessionRenamed = (cb: (e: { sessionId: string; title: string }) => void) =>
  listen<{ sessionId: string; title: string }>('session://renamed', (e) => cb(e.payload));

/** A chat was given full access, or had it taken back, in any window. */
export const onSessionAccess = (cb: (sessionId: string) => void) =>
  listen<{ sessionId: string }>('session://access', (e) => cb(e.payload.sessionId));

/** A single session was deleted in *any* window (e.g. `regenerate()`'s
    background cleanup of the session it forked away from, or a user-driven
    delete from the sidebar) — same cross-window-staleness reason as
    `onSessionCreated`. Distinct from `onSessionsCleared` below, which is the
    bulk "delete everything" case. Payload lets a window check whether the
    deleted session is the one it currently has open. */
export const onSessionDeleted = (cb: (sessionId: string) => void) =>
  listen<{ sessionId: string }>('session://deleted', (e) => cb(e.payload.sessionId));

/** A completion/failure notification was clicked for a session no longer bound
    to any specific window (the window that had it switched to a different chat
    in the meantime) — targets exactly one already-open window via `emit_to`
    (`windows::focus_or_open_session`), asking it to reload that session rather
    than opening a generic blank one. */
export const onAdoptSession = (cb: (info: SessionInfo & Record<string, unknown>) => void) =>
  listen<SessionInfo & Record<string, unknown>>('chat://adopt-session', (e) => cb(e.payload));

/** Folder state (create/rename/delete/assign) changed in *any* window
    (Round-5) — same cross-window-staleness reason as `onSessionCreated`, but
    for the app-side chat-folder mapping the other window's sidebar renders. */
export const onFoldersChanged = (cb: () => void) => listen('folders://changed', () => cb());

/** Every session was just deleted (Settings → General "Clear all chat
    history") — same cross-window staleness reason as `onSessionCreated`. */
export const onSessionsCleared = (cb: (deleted: number) => void) =>
  listen<{ deleted: number }>('session://cleared', (e) => cb(e.payload.deleted));

/** A scheduled task was created/updated/deleted/toggled — same cross-window
    staleness pattern as `onFoldersChanged`, in case the Settings window and
    another window are both open. */
export const onScheduledTasksChanged = (cb: () => void) =>
  listen('scheduled_tasks://changed', () => cb());

/** A line of a running `/ssh` script's output. */
export const onSshOutput = (cb: (e: SshOutputLine) => void) =>
  listen<SshOutputLine>('ssh://output', (e) => cb(e.payload));

export interface ProviderHealth {
  /** The card whose reachability this is; only a chat on it cares. */
  provider_id: string;
  reachable: boolean;
  host?: string;
  name?: string;
}
export const onProviderHealth = (cb: (h: ProviderHealth) => void) =>
  listen<ProviderHealth>('provider://health', (e) => cb(e.payload));

/** A card's reasoning-ladder detection finished (`bigtiny::effort`). */
export const onEffortDetected = (cb: (p: EffortDetectedPayload) => void) =>
  listen<EffortDetectedPayload>('provider://effort-detected', (e) => cb(e.payload));

/** Fired after a provider is (de)activated + goosed respawns (Round-2 item 4).
    The payload carries the stamped session's provider/model so the invoking
    window can update its live session in place (see `ProviderActivatedPayload`);
    callers that only need to re-fetch can ignore the argument. */
export const onProviderActivated = (cb: (p: ProviderActivatedPayload) => void) =>
  listen<ProviderActivatedPayload>('provider://activated', (e) =>
    cb(e.payload ?? { session_id: null, provider_id: null, model: null })
  );

/** Called once, right after mount, by every window's `main.tsx`. Lets the
    Rust-side dev-only load watchdog (`windows::spawn_load_watchdog`) tell a
    window that's still loading apart from one whose first navigation failed
    and will never load on its own. Cheap to call in production too — nothing
    there reads `booted_windows`, since the watchdog itself is compiled out. */
export const windowReady = (): Promise<void> => invoke<void>('window_ready');

/** Pre-stream overlay submission failed after hiding the overlay; restores the
    user's prompt text and displays the error notice. */
export const onOverlaySubmitFailed = (cb: (p: { text: string; error: string }) => void) =>
  listen<{ text: string; error: string }>('overlay://submit-failed', (e) => cb(e.payload));

/** Overlay window was just shown/focused via hotkey or tray. */
export const onOverlayShown = (cb: () => void) => listen('overlay://shown', () => cb());

/** A right-click in THIS window (the WebView2 bridge, `context_menu.rs`):
    only this window's. */
export const onContextMenuRequested = (cb: (p: MenuRequest) => void): Promise<UnlistenFn> =>
  getCurrentWebviewWindow().listen<MenuRequest>('context-menu://requested', (e) => cb(e.payload));
