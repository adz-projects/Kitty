// Shared TS types. Mirror the Rust structs by hand; keep in sync.
// Pairs:
//   Config / NotificationPrefs  <-> src-tauri/src/config/mod.rs
//   StackStatus <-> src-tauri/src/state.rs; StackStatusPayload <-> src-tauri/src/lifecycle/health.rs
//   StartupPhase <-> src-tauri/src/state.rs; StartupPhasePayload <-> src-tauri/src/lifecycle/mod.rs

import type { GoogleCard } from './google';

export interface NotificationPrefs {
  task_complete: boolean;
  approval_needed: boolean;
  task_failed: boolean;
  stack_degraded: boolean;
}

export interface Config {
  hotkeys: string[];
  clipboard_hotkey: string | null;
  open_window_hotkey: string | null;
  default_context_folder: string | null;
  recent_working_dirs?: string[];
  overlay_prompt_history?: string[];
  setup_completed: boolean;
  theme: string;
  /** Built-in theme palette & typography style: `classic` | `modern` | `cli`. */
  theme_style?: string;
  notifications: NotificationPrefs;
  providers: ProviderProfile[];
  active_provider_id: string | null;
  /** The default was retired (the "On this device" type): ask for another. */
  needs_default_provider: boolean;
  /** Remembered handoff-gate answer (`keep` / `clean`); absent asks each time. */
  handoff_gate_choice?: string | null;
  /** Every earlier chats base, newest last, so chats left there still count
      as Kitty's own. */
  chats_roots_history?: string[];
  /** `imported` or `dismissed` once the V1 data offer has been answered. */
  v1_import_state?: string | null;
  show_artifacts: boolean;
  /** Show the model's task plan as a checklist in the chat (off: its calls
      are hidden). */
  show_task_plans?: boolean;
  /** Whether the in-process behavioral-memory (pathway) engine, linked
      directly into the BigTiny daemon, is active for this install. */
  adaptive_pathway_enabled: boolean;
  /** Ollama model tag used for the pathway engine's belief embeddings — one
      pinned tag shared by every user regardless of chat provider, so learned
      vectors live in the same space. */
  adaptive_pathway_embedding_model: string;
  /** Whether the in-process declarative factual-memory (memorabilia) engine,
      linked into the BigTiny daemon alongside pathway, is active for this
      install. Off by default; reuses pathway's shared embedding model. */
  memorabilia_enabled: boolean;
  /** BigTiny background context-compaction settings — relayed to the daemon
      as `BIGTINY_SUMMARIZER__*` env vars at spawn time (Rust `Config::summarizer`,
      mirrors `bigtiny/config.py`'s `SummarizerConfig`). A daemon restart is
      needed for a change here to take effect. */
  summarizer: SummarizerSettings;
  specialists: SpecialistSettings;
  /** BigTiny context-window/compaction budget settings — relayed as
      `BIGTINY_TOKEN_MANAGEMENT__*` env vars at spawn time (Rust
      `Config::token_management`, mirrors `bigtiny/config.py`'s
      `TokenManagementConfig`). A daemon restart is needed for a change
      here to take effect. */
  token_management: TokenManagementSettings;
  /** BigTiny pre-flight memory recall settings — relayed as
      `BIGTINY_MEMORY__*` env vars at spawn time (Rust `Config::memory`,
      mirrors `bigtiny_rust`'s `MemoryConfig`). A daemon restart is needed
      for a change here to take effect. */
  memory: MemorySettings;
}

export interface SummarizerSettings {
  enabled: boolean;
  /** Local summarizer model file (`.gguf`), resolved into
      `BIGTINY_LLAMA__MODEL_PATH` at spawn. */
  model: string;
}

export interface TokenManagementSettings {
  max_context_tokens: number;
  max_live_tail_tokens: number;
  message_mask_head_lines: number;
  message_mask_tail_lines: number;
}

/** BigTiny pre-flight memory recall settings — relayed as
    `BIGTINY_MEMORY__*` env vars at spawn time (Rust `Config::memory`,
    mirrors `bigtiny_rust`'s `MemoryConfig`). A daemon restart is needed for
    a change here to take effect. */
export interface MemorySettings {
  /** Minimum FTS5 bm25 relevance score for pre-flight recall (higher =
      fewer, more relevant hits). `null` disables the gate. */
  bm25_threshold: number | null;
}

/** Daemon-global (all-session, process-lifetime) pre-flight memory recall
    telemetry — backs Settings > Advanced's "% of prompts with injected
    context" readout. */
export interface MemoryStats {
  total_prompts: number;
  injected_prompts: number;
  injection_rate_pct: number;
}

// --- Decision model (lifecycle::decider) ---
export type DeciderFeature =
  'tool_gating' | 'ingest_gate' | 'page_classify' | 'shell_screen' | 'cartridge_variant';

/** Mirrors `config::DeciderSettings`. An empty `url` means no decision model. */
export interface DeciderSettings {
  dialect: string;
  url: string;
  model: string | null;
  features: Record<DeciderFeature, boolean>;
  /** Only the thresholds the user changed; the rest are the model's defaults. */
  thresholds: Record<string, number>;
  /** A memorabilia paragraph-screen question set from config.json; never
      edited in Settings, and kept by the Rust side when a save omits it. */
  paragraph_screen?: unknown;
  /** Optional fallback decision model, tried only when the primary endpoint
      fails a call. `null`/absent means no fallback. */
  secondary?: DeciderSecondary | null;
}

/** A fallback decision model (see {@link DeciderSettings.secondary}). */
export interface DeciderSecondary {
  dialect: string;
  url: string;
  model: string | null;
}

/** Settings → Memorabilia → Overnight learning (`config::OvernightSettings`). */
export interface OvernightSettings {
  enabled: boolean;
  /** Local time, HH:MM; the window may wrap midnight. */
  start: string;
  end: string;
  /** Move behavioural-memory learning into the window too. */
  pathway: boolean;
  /** Wake the computer at the window's start (a Windows scheduled task). */
  wake: boolean;
  /** Also run small bounded memory batches during daytime idle periods. */
  idle_micro?: boolean;
}

/** Which model chat compaction and titles run on (`config::providers::summarizer`). */
export type SummarizerModelSetting =
  { kind: 'local' } | { kind: 'chat' } | { kind: 'provider'; provider_id: string; model: string };

/** Which model the memory engines learn with (`config::providers::learning`). */
export type LearningModelSetting =
  { kind: 'auto' } | { kind: 'chat' } | { kind: 'provider'; provider_id: string; model: string };

/** What the engine's last overnight pass did (`OvernightReport`). */
export interface OvernightReport {
  unscreened_dropped: number;
  captures_chunked: number;
  candidates_added: number;
  clusters_promoted: number;
  chunks_promoted: number;
  candidates_merged: number;
  candidates_expired: number;
  extraction_attempted: number;
  extraction_succeeded: number;
  extraction_failed: number;
  propositions_written: number;
  finished: boolean;
  trigger?: 'window' | 'catch_up' | 'run_now' | 'idle_micro';
  ended_at?: string;
}

export interface OvernightEngineStatus {
  status: {
    config: Omit<OvernightSettings, 'wake'> | null;
    last_started: string | null;
    last_finished: string | null;
    last_report: OvernightReport | null;
    running: boolean;
    run_now_until: string | null;
    keeping_awake: boolean;
    idle_secs: number | null;
    on_ac_power: boolean | null;
  };
  backlog: {
    unscreened: number;
    screened: number;
    candidates_waiting: number;
    pending_extraction: number;
  } | null;
}

export interface OvernightView {
  settings: OvernightSettings;
  /** `null` when the engine could not be reached. */
  engine: OvernightEngineStatus | null;
  wake_task_registered: boolean;
  wake_timers: { ac: boolean | null; dc: boolean | null };
  supported: boolean;
}

export interface DeciderProbe {
  ok: boolean;
  model: string | null;
  rtt_ms: number;
  error: string | null;
}

export interface DeciderFeatureStats {
  calls: number;
  answered: number;
  failed: number;
  acted: number;
}

export interface DeciderDefaults {
  dialects: string[];
  default_thresholds: Record<string, number>;
}

// --- Providers (Phase 5) ---
export type NetworkTier = 'local' | 'personal' | 'remote';
/** `local` is the in-process engine (docs/ANDROID.md §3) — no endpoint, no
    key. `ollama` means a server the *user* runs; Kitty stopped managing one
    in Phase 2b but kept the dialect, since the daemon gives it a dedicated
    sampling profile and `top_k`/`min_p` wire support. */
export type ProviderType =
  | 'local'
  | 'ollama'
  | 'openrouter'
  | 'anthropic'
  | 'openai'
  | 'fireworks'
  | 'deepinfra'
  | 'custom_openai';

/** A model server answering on this computer (`scan_local_servers`). */
export interface LocalServer {
  kind: 'ollama' | 'lmstudio' | 'llama_server';
  label: string;
  provider_type: ProviderType;
  base_url: string;
  model_count: number;
}

export interface ProviderProfile {
  id: string;
  name: string;
  provider_type: ProviderType;
  base_url: string;
  is_trusted: boolean;
  /** What its models may do (Settings → Providers). Absent on a new provider
      until the user changes a level: it then starts with the suggested ones. */
  access?: AccessPolicy | null;
  /** Whether this provider may host specialist runs: `"preferred"`,
      `"allowed"` (the default when absent) or `"never"`. The first thing the
      daemon's host picker consults — the only signal it has that reflects
      intent rather than measurement. */
  subagent_role?: string | null;
  temperature: number | null;
  top_p: number | null;
  /** llama.cpp/Ollama sampling extension, only ever sent to a self-hosted
      (ollama/custom_openai) endpoint — no effect on hosted OpenAI-compatible
      or Anthropic providers. */
  top_k: number | null;
  /** Same scoping as top_k. */
  min_p: number | null;
  /** Repetition control. Unlike temperature/top_p, `null` here does NOT mean
      "send nothing" — BigTiny fills in a repetition-safe default for
      self-hosted providers when this is unset, because llama-server's own
      default disables repetition control entirely (this is what let a
      quantized Qwen model stream an unbounded repetition loop). Set this to
      override that default, not to enable a penalty that doesn't otherwise
      exist. */
  presence_penalty: number | null;
  frequency_penalty: number | null;
  /** Hard cap on one reply's length. `null` gets BigTiny's own default for
      self-hosted providers (see presence_penalty). */
  max_tokens: number | null;
  context_length: number | null;
  /** On a model card: the user marked its model as reading images, which
      widens image support beyond name-based detection (see
      `vision_models.ts`). Always false on a stored provider. */
  supports_vision: boolean;
  /** Every model the provider listed (a card: its one model). */
  models: string[];
  /** The models the user checked: the ones in Kitty's model list. */
  enabled_models: string[];
  /** Card ids from before setups (`model -> id`); kept by the backend. */
  model_ids: Record<string, string>;
  /** Models marked as reading images (for models the catalog does not know). */
  vision_models: string[];
  /** Each model's known context window. */
  context_lengths: Record<string, number>;
  /** On a model card only: the provider it belongs to. */
  provider_id?: string | null;
  /** Custom system prompt; `null` = the built-in default. Applied by the
      backend as the session's persona when a chat is created on (or moved
      to) this card, so scheduled runs get it too. */
  system_prompt: string | null;
  /** Override for how long `session/prompt` tolerates silence before giving
      up, in seconds (default 300 when `null`). Raise this for a provider known
      to have long gaps between streamed updates (e.g. a slow Tailscale-hosted
      host); lower it if a long silence there reliably means "stuck" and
      waiting 5 minutes to find out is worse than a false-positive retry. */
  prompt_idle_timeout_secs: number | null;
  /** The `-np`/`--parallel` slot count this provider's own llama-server(-
      compatible) endpoint was started with, when known. `null` (the
      default) means never pin this provider's turns to a KV-cache slot —
      correct for Ollama and any endpoint not deliberately running a
      multi-slot llama-server. For prompt-cache determinism this must match
      the server's actual `--parallel` value exactly; a mismatch doesn't
      error, it just silently thrashes the KV cache instead of pinning it. */
  parallel_slots: number | null;
  /** Override for whether the model can call tools; `null` = detect. */
  supports_tools?: boolean | null;
  /** Why this card can no longer be used (`"unsupported"` for the retired
      "On this device" type), or `null`. */
  disabled_reason?: string | null;
  created_at: string;
}

/** A provider's model, described from OpenRouter's catalog
    (`ai_models/mod.rs`). Lists arrive already ranked: intelligence less
    age. */
export interface ModelInfo {
  provider_id: string;
  provider_name: string;
  provider_type: string;
  model: string;
  /** The model's card id, once it has one. */
  card_id: string | null;
  name: string;
  /** Checked: in the user's model list. */
  enabled: boolean;
  vision: boolean;
  in_catalog: boolean;
  created: number | null;
  /** $ per million output tokens. */
  price_out_per_m: number | null;
  /** $ per million input tokens. */
  price_in_per_m: number | null;
  /** '$' ≤ $3, '$$' ≤ $8, '$$$' above (per million output tokens). */
  price_tier: '$' | '$$' | '$$$' | 'free' | null;
  intelligence: number | null;
  context_length: number | null;
}

/** A provider as Settings → Providers shows it (mirrors Rust
    `ProviderAccountView`): every listed model, described and ranked. */
export interface ProviderAccountView extends ProviderProfile {
  network_tier: NetworkTier;
  has_secret: boolean;
  requires_key: boolean;
  model_infos: ModelInfo[];
}

/** A setup: one of a provider's checked models with the user's own name,
    default thinking level, context length, system prompt and specialist
    role. What chats, scheduled tasks and specialists run on. Mirrors
    `config::providers::Setup`. Sampling settings are carried but have no
    controls. */
export interface Setup {
  id: string;
  name: string;
  provider_id: string;
  model: string;
  /** The level a chat starts at; `null`/absent = the model's own default. */
  effort?: string | null;
  /** `null`/absent = the window detected for the model. */
  context_length?: number | null;
  /** `null`/absent = Kitty's built-in prompt. Reaches new chats only. */
  system_prompt?: string | null;
  /** `"preferred"`, `"allowed"` (when absent) or `"never"`. */
  subagent_role?: string | null;
  /** Where it is stricter than its provider: only the levels that differ. */
  access?: AccessPolicy | null;
  temperature?: number | null;
  top_p?: number | null;
  top_k?: number | null;
  min_p?: number | null;
  presence_penalty?: number | null;
  frequency_penalty?: number | null;
  max_tokens?: number | null;
  created_at: string;
}

/** A setup as its card: the provider's connection with the setup's model,
    name and settings (`id` and `name` are the setup's). */
export interface ProviderView extends ProviderProfile {
  setup: Setup;
  network_tier: NetworkTier;
  has_secret: boolean;
  /** The default setup for new chats. */
  active: boolean;
  info: ModelInfo;
  /** Resolved image support: the manual `supports_vision` override, else what
      the backend discovered from the provider itself (Ollama's `/api/show`
      `capabilities`, OpenRouter's `architecture.input_modalities`) and
      remembered per provider+model. `null` means no evidence either way, and
      the caller falls back to `vision_models.ts`'s name patterns.

      Note this can be `false` where the name patterns would say true — a
      provider reporting its own capabilities outranks a regex over its name.
      Mirrors `ProviderView::accepts_images` in commands/provider.rs. */
  accepts_images: boolean | null;
  /** Whether the model can call tools: the override, else detected. Decides
      whether dropped files go as paths or are inlined. */
  tools_supported: boolean;
  /** The card's detected reasoning ladder (mirrors `EffortSummary`). */
  effort: EffortSummary;
}

/** Where a card's reasoning ladder came from. */
export type EffortSource =
  'provider_api' | 'open_router' | 'chat_template' | 'hugging_face' | 'ollama' | 'heuristic';

/** One card's detected reasoning ladder, for Settings → Providers. Mirrors
    `bigtiny::effort::EffortSummary`. */
export interface EffortSummary {
  /** Ascending, Off excluded. Empty with `can_disable: false` and a
      `detected_at` means the model has no reasoning control. */
  levels: string[];
  can_disable: boolean;
  source: EffortSource | null;
  source_label: string | null;
  /** Unix seconds; `null` when never detected. */
  detected_at: number | null;
  detecting: boolean;
}

/** `provider://effort-detected`: a card's ladder detection finished. */
export interface EffortDetectedPayload {
  provider_id: string;
  changed: boolean;
}

/** `GET /api/v1/key`'s `data` object — only the fields Kitty's UI reads are
    named; the rest (byok_usage*, include_byok_in_limit, ...) pass through
    unread rather than being modeled in full. */
export interface OpenRouterCredits {
  label: string;
  limit: number | null;
  limit_remaining: number | null;
  usage: number;
  is_free_tier: boolean;
  [key: string]: unknown;
}

/** A file attached to a chat (Round-2 item 13): UTF-8 text, or a base64 data URL. */
export interface FileAttachment {
  name: string;
  kind: 'text' | 'binary';
  content: string;
  mime: string | null;
}

/** App-side chat-folder state (Round-2 item 15): folder list + session→folder map. */
export interface FolderData {
  folders: string[];
  assignments: Record<string, string>;
}

/** Mirrors `config::scheduled_tasks::Schedule` — a Rust internally-tagged
    enum, so the discriminant lives in `kind`. */
export type Schedule =
  | { kind: 'one_shot' }
  | { kind: 'recurring'; interval_secs: number }
  /** A 5-field crontab rule in local time. */
  | { kind: 'calendar'; cron: string };

/** A task the engine runs on schedule. Mirrors
    `commands::scheduled_tasks::TaskView`. Times are ISO 8601. */
export interface ScheduledTask {
  id: string;
  name: string;
  prompt: string;
  cwd: string | null;
  /** The card it runs on; `null` = the default card when it fires. */
  provider_id: string | null;
  schedule: Schedule;
  /** When it runs, in words. */
  when: string;
  /** When it next runs, if it will. */
  next_fire: string | null;
  enabled: boolean;
  last_run_at: string | null;
  /** `running` | `completed` | `completed_with_denied_tools` | `failed`. */
  last_status: string | null;
  /** The chat the last run happened in. */
  last_session_id: string | null;
}

/** A GGUF on disk. Mirrors `models::InstalledModel` + `commands::LocalModel`. */
export interface LocalModel {
  id: string;
  file: string;
  path: string;
  size_bytes: number;
  info?: GgufInfo | null;
  /** A file that goes with the model is missing (the summarizer's drafter);
      downloading the model again fetches only that. */
  incomplete?: boolean;
}

/** What this computer's summarizer last ran on (the engine's `llama::Status`). */
export interface SummarizerRun {
  mode: 'gpu_dflash2' | 'gpu' | 'gpu_basic' | 'cpu';
  device: string | null;
  /** Whether this computer has a graphics device it could use. */
  gpu_found: boolean;
}

/** Partial GGUF header — every field optional because the reader stops at
    what the model card needs and reports nothing it couldn't parse. */
export interface GgufInfo {
  architecture?: string | null;
  context_length?: number | null;
  embedding_length?: number | null;
  quantization?: string | null;
}

/** One delegate agent the model can call mid-turn, as `/api/specialists`
    reports it. Mirrors Rust `bigtiny::specialists::Specialist`.

    Replaces the old client-side `Recipe`, which was a prompt template the user
    invoked by a `/slug` they had to learn. A specialist is chosen by the model
    from the user's ordinary request, so `description` is the load-bearing
    field: it is the only text the model routes on. */
export interface Specialist {
  id: string;
  name: string;
  description: string;
  system_prompt: string;
  provider: string | null;
  model: string | null;
  /** Exact tool names. Enforced daemon-side at dispatch, not merely used to
      shape what the delegate is offered. */
  tool_allow: string[];
  /** JSON Schema the delegate's answer must validate against, or null for
      prose. */
  response_schema: unknown | null;
  max_steps: number;
  /** Absolute reasoning-token ceiling for a run. Exclusive with the fraction;
      both null inherits the daemon default. */
  reasoning_cap_tokens: number | null;
  /** Share of the delegate's remaining context window it may spend thinking. */
  reasoning_cap_fraction: number | null;
  /** `"per_ref"` splits one call with N refs into N delegates. */
  fan_out: string | null;
  /** Runs of this specialist allowed at once; null is the global limit only. */
  max_concurrent: number | null;
  enabled: boolean;
  /** Seeded by the daemon and shared by every app: editable only by saving one
      of the same name (which shadows it for this app), never deletable. */
  builtin: boolean;
}

/** Fields supplied when saving a specialist. The daemon keys on `name`, so
    there is no id: saving an existing name edits it, and saving a built-in's
    name creates this app's override of it. */
export interface SpecialistInput {
  name: string;
  description: string;
  system_prompt: string;
  provider: string | null;
  model: string | null;
  tool_allow: string[];
  response_schema: unknown | null;
  max_steps: number | null;
  reasoning_cap_tokens: number | null;
  reasoning_cap_fraction: number | null;
  fan_out: string | null;
  max_concurrent?: number | null;
  enabled: boolean;
}

/** Limits on delegate runs, relayed to the daemon at spawn. Changing any of
    these needs a daemon restart, which the engine-restart banner surfaces. */
export interface SpecialistSettings {
  /** Global master switch. When false the specialists MCP server is
      unregistered and the model can't delegate at all. Toggled live via
      get/setSpecialistsEnabled (no daemon restart). */
  enabled: boolean;
  /** Models that may never host a delegate. Exact ids, or `prefix*`. */
  model_deny: string[];
  /** Whether the premium-tier seeding has run. Distinguishes "not asked yet"
      from "cleared deliberately", so an emptied list stays empty. */
  seeded: boolean;
  timeout_secs: number;
  max_concurrent: number;
  /** The models a `/debate` may seat personas on; empty uses the setups. */
  debate_panel: DebateSeat[];
  /** Kitty switched off its copies of `extractor` and `analyst` once. */
  builtins_retired: boolean;
}

/** One Debate panel seat. Mirrors `config::providers::DebateSeat`; a new seat
    is sent with an empty `id` and comes back with one. */
export interface DebateSeat {
  id: string;
  name: string;
  provider_id: string;
  model: string;
}

/** One recorded delegate run. Routing depends entirely on each specialist's
    description, and a vague one does not fail — it just gets used for the wrong
    things. This is how that becomes visible. */
export interface SpecialistRun {
  id: string;
  specialist: string | null;
  /** The delegate's own session, for reading what it actually did. */
  session_id: string | null;
  status: string;
  started_at: string | null;
  summary: string | null;
  /** Where it actually ran (the fallback chain may move it off its pin). */
  provider_id: string | null;
  model: string | null;
}

/** What a session may reach because the user granted it, from
    `GET /api/chat/{id}/allowed_dirs`. Deliberately not the full sandbox set:
    that also contains the daemon's data root and its plugins' cache
    directories, which are machinery rather than choices. */
export interface SessionAllowedDirs {
  chat_dir: string | null;
  cwd: string | null;
  /** Every working folder set during this session. These accumulate, so the
      one named on the pill is usually not the only one. */
  working_dirs: string[];
  attached_paths: string[];
}

/** A specialist this turn delegated to, as reported by `chat://subagent-status`
    (the daemon's `subagent_status` SSE frame). `child_session_id` is the
    delegate's own session — the click-through for when its structured report
    was not enough. */
/** One row of a read-only transcript (`fetchSessionTranscript`). `tools` holds
    the names of any tool calls that turn made — enough to see the shape of a
    delegate's run without shipping every argument blob into Settings. */
export interface TranscriptRow {
  role: string;
  text: string;
  tools: string[];
}

export interface SubagentStatusEvent {
  session_id: string;
  child_session_id: string;
  specialist: string;
  status: 'started' | 'completed' | 'failed';
  error?: string | null;
  /** What the delegate is actually running on — routinely a different provider
      AND model from the session that started it (the daemon's
      `subagent_pick::choose_host` decides). Absent from a daemon older than
      this field. */
  provider_id?: string | null;
  model?: string | null;
}

/** Mirrors Rust `log_capture::LogEntry` — one captured WARN/ERROR tracing
    event, powering Settings → Advanced's error log. */
export interface LogEntry {
  timestamp: string;
  level: string;
  target: string;
  message: string;
}

/** Whether a load-time engine setting is waiting on a daemon restart
    (docs/ANDROID.md §6.4). Mirrors `lifecycle::engine_restart::EngineRestartState`. */
export interface EngineRestartState {
  /** A setting changed and the running daemon no longer matches the config. */
  reload_required: boolean;
  /** The restart is waiting: on Kitty's own reply, or on `blocked_by`. */
  restart_pending: boolean;
  /** Who the engine said is in the way, the last time Kitty asked. */
  blocked_by: RestartBlocker[];
  /** Set when the restart updates the engine: [running, bundled] versions. */
  engine_update?: [string, string] | null;
}

/** Mirrors `lifecycle::engine_restart::RestartBlocker`. */
export interface RestartBlocker {
  app_id: string;
  display_name: string;
  /** `attached` (another app is using the engine) or `active_turn`. */
  reason: string;
}

/** Mirrors `lifecycle::engine_restart::RestartOutcome`. */
export interface RestartOutcome {
  restarted: boolean;
  blocked_by: RestartBlocker[];
  /** Whether Kitty started the engine it is now attached to. */
  spawned_by_us: boolean;
}

/** Where the memory engines stand. Mirrors `lifecycle::memory::MemoryStatus`. */
export interface MemoryStatus {
  /** The embedding model is on disk. */
  model_installed: boolean;
  /** The running engine loaded it (false with `model_installed`: a restart is due). */
  engine_has_embeddings: boolean;
  pathway_active: boolean;
  memorabilia_active: boolean;
  memorabilia_supported: boolean;
}

/** `chat://notice`: something about a turn the user should know, shown
    inline. `failover`: the model changed mid-chat; `step_limit`: the turn
    ran out of steps. */
export interface ChatNoticeEvent {
  session_id: string;
  kind: 'failover' | 'step_limit' | 'effort_updated';
  message: string | null;
  reason?: 'pinned_unavailable' | 'no_tool_support' | 'error_switch' | null;
  provider_id?: string | null;
  from_provider_id?: string | null;
  model?: string | null;
}

/** How far a capability is granted. Mirrors `bigtiny2_protocol::Level`. */
export type AccessLevel = 'off' | 'ask' | 'on';

/** What a provider's models may do with Kitty's tools. Mirrors
    `bigtiny2_protocol::AccessPolicy`. */
export interface AccessPolicy {
  /** Capability id → level. */
  levels: Record<string, AccessLevel>;
  /** MCP server id → level, for the servers with one of their own. */
  servers: Record<string, AccessLevel>;
  /** Every other MCP server. */
  servers_default?: AccessLevel | null;
}

/** One row of the permissions list. Mirrors `providers::access::Capability`. */
export interface AccessCapability {
  id: string;
  group: string;
  label: string;
  help: string;
  /** Whether "ask" is a choice, or it is only on or off. */
  can_ask: boolean;
}

/** What the permission controls show (`get_access_options`). The rows come
    from Rust, so a new capability needs nothing here. */
export interface AccessOptions {
  groups: { id: string; title: string; help: string }[];
  capabilities: AccessCapability[];
  /** The levels a trusted, and an untrusted, provider starts with. */
  trusted: AccessPolicy;
  untrusted: AccessPolicy;
  /** The MCP servers the user added; `null` while the engine is not up. */
  servers: { id: string; name: string; enabled: boolean }[] | null;
  /** The connected Google accounts; `null` while Google is off. */
  google_accounts: { id: string; name: string; email: string }[] | null;
  /** Google is on, but the engine could not say which accounts there are. */
  google_unknown: boolean;
  /** An older engine is still running, which may not enforce the levels. */
  engine_outdated: boolean;
}

/** What limits a chat (`get_session_access`). */
export interface SessionAccess {
  /** The user gave this one chat full access. */
  full: boolean;
  /** Whether the chat can be pointed at another folder. */
  working_folder: boolean;
  /** Its provider limits something. */
  limited: boolean;
}

/** An approval waiting on a person. Mirrors `approvals::PendingApproval`. */
export interface PendingApproval {
  action_id: string;
  session_id: string;
  tool_name: string;
  tool_args: unknown;
  /** Why it was not answered automatically. */
  warning: string | null;
  /** What "Always allow" would cover. */
  always_scope: { args_pattern: string | null; label: string };
  /** Whether "Always allow" is offered: not for a shell command reaching
      outside the chat's folders, which the engine asks about every time. */
  can_always_allow?: boolean;
  /** A scheduled run's approval, denied on its own if left unanswered. */
  scheduled: boolean;
  /** What to show instead of the arguments: a question about Google. */
  card?: GoogleCard | null;
}

/** A stored "Always allow" rule. Mirrors the daemon's `HITLRuleRow`. */
export interface AllowRule {
  id: number;
  tool_name: string;
  args_pattern: string | null;
  decision: string;
  /** The provider the answer was given for; absent on one from before
      answers belonged to a provider. */
  scope?: string | null;
  created_at: string | null;
}

/** Mirrors `commands::window::EngineInfo`. */
export interface EngineInfo {
  spawned_by_us: boolean;
  daemon_version: string | null;
  can_restart: boolean;
}

/** One `models://progress` event. Keyed by `download_id` so several
    concurrent downloads stay distinguishable. */
export interface DownloadProgress {
  download_id: string;
  model: string;
  received: number;
  total?: number;
  done: boolean;
  error?: string;
}

/** Bacon notebook MCP server switch (`get_bacon_mcp_status`). */
export interface BaconMcpStatus {
  /** Bacon is installed on this machine. */
  installed: boolean;
  enabled: boolean;
  path: string | null;
  registered: boolean;
}

/** A BigTiny MCP server registration — daemon-global, live over REST (no
    restart to add/edit/delete/toggle). `streamable_http` is the MCP spec's
    successor to the old two-endpoint `sse` transport: a single POST endpoint,
    response framed as plain JSON or one SSE `data:` frame. `headers` carries
    auth for either remote transport (e.g. `{"Authorization": "Bearer ..."}`)
    — `stdio` never uses `url`/`headers`. */
export interface McpServer {
  id: string;
  name: string;
  transport: 'stdio' | 'sse' | 'streamable_http';
  command: string | null;
  args: string[];
  url: string | null;
  env: Record<string, string>;
  headers: Record<string, string>;
  enabled: boolean;
  status: 'connected' | 'disconnected' | 'error';
  error_message: string | null;
}

/** Input to `ipc.addMcpServer` — mirrors `McpServer` minus the server-assigned
    id/status fields. */
export interface McpServerSpec {
  name: string;
  transport: 'stdio' | 'sse' | 'streamable_http';
  command?: string | null;
  args?: string[];
  url?: string | null;
  env?: Record<string, string>;
  headers?: Record<string, string>;
  enabled?: boolean;
}

/** Input to `ipc.updateMcpServer` — every field optional, only what's set is
    changed. */
export interface McpServerPatch {
  name?: string;
  transport?: 'stdio' | 'sse' | 'streamable_http';
  command?: string | null;
  args?: string[];
  url?: string | null;
  env?: Record<string, string>;
  headers?: Record<string, string>;
  enabled?: boolean;
}

// --- Wizard ---
/** Result of `validate_setup` — powers the wizard's Done-step summary/soft
    Finish gate and Setup & Repair's lighter re-check. */
export interface SetupValidation {
  ready: boolean;
  issues: string[];
  adaptive_pathway_ok: boolean;
  /** Where repair opens: the first wizard step that is not right. */
  first_broken_step: 'engine' | 'provider' | 'models' | null;
}

// Serde `rename_all = "snake_case"` on the Rust enum.
export type StackStatus = 'starting' | 'ok' | 'backend_down';

export interface StackStatusPayload {
  status: StackStatus;
  detail: string | null;
}

// One-time startup progress, separate from StackStatus (which is a
// steady-state health readout and has no concept of "spawning"/"warming").
// `ready` has no further bearing on chat availability once reached.
export type StartupPhase = 'spawning_backend' | 'warming_model' | 'ready';

export interface StartupPhasePayload {
  phase: StartupPhase;
}

// Payload of `provider://activated` (emitted by `activate_provider`). Carries
// the *profile* id (what the badge resolves against, not the daemon id) and the
// model the invoking window's session was stamped with, so that window can
// update its live session's provider/model without a session reload. All three
// are null when no session was stamped (e.g. a global activation from Settings).
export interface ProviderActivatedPayload {
  session_id: string | null;
  provider_id: string | null;
  model: string | null;
}

// --- Behavioral-memory (pathway) engine — in-process inside BigTiny, see
// `plugins/adaptive-pathway_rust` and `plugins/bigtiny_rust/src/routes/pathway.rs`. ---

/** Readiness of the shared `qwen3-embedding:0.6b` Ollama model the pathway
    engine uses for belief embeddings — `downloading`/`missing` degrades
    gracefully to the engine's lexical-hashing fallback rather than reading
    as an outage. Mirrors `src-tauri/src/lifecycle/embedding.rs`. Queried
    only via the `adaptive_pathway://embedding_status` event (no on-demand
    getter command exists) — see `onAdaptivePathwayEmbeddingStatus`. */
export type EmbeddingModelStatus = 'unknown' | 'present' | 'downloading' | 'missing';

export interface AdaptivePathwayEmbeddingStatusPayload {
  status: EmbeddingModelStatus;
}

/** Connection state of the `pathway` in-process MCP server inside BigTiny.
    `status` is BigTiny's row field (`connected`/`error`/`disconnected`);
    `tool_count` is how many pathway tools (`record`/`forget`) are actually
    registered for the LLM tool list — 0 while connected-but-broken or
    unregistered. */
export interface AdaptivePathwayMcpStatus {
  status: string;
  error_message: string | null;
  tool_count: number;
}

/** A single behavioral-memory belief, as returned by `GET /api/pathway/beliefs`
    (`plugins/bigtiny_rust/src/routes/pathway.rs::list_beliefs`). */
export interface PathwayBelief {
  id: string;
  text: string;
  layer: 'identity' | 'context' | 'conversation';
  kind?: 'preference' | 'stance' | 'context' | 'trait';
  confidence: number;
  tested: boolean;
  domain: string | null;
  support_count: number;
  distinct_sessions: number;
  contradict_count: number;
  pinned: boolean;
}

/** `GET /api/pathway/stats` result — belief counts by layer plus
    embedding-model-migration progress (see
    `migrations/005_belief_embedding_model.sql` and
    `background::reembed_stale_beliefs` in `adaptive-pathway_rust`). */
export interface PathwayStats {
  total: number;
  tested?: number;
  contradicted?: number;
  avg_confidence?: number;
  by_layer: Record<string, number>;
  embedding_migration: {
    /** Beliefs still tagged with a stale embedding model, awaiting the
        background re-embed pass. */
    pending: number;
    current_model: string;
  };
  /** Learning progress. Absent from engines before 2.4.1. */
  learning?: {
    /** The newest learn pass's audit time, or `null` if none ever ran. */
    last_learn_at: string | null;
    /** This app's sessions with messages past their learn watermark. */
    unlearned_sessions: number;
  };
  /** Single-session inferred observations awaiting cross-session synthesis. */
  staged?: {
    pending: number;
    sessions: number;
  };
  /** Engagement rates for active behavioral directives (Phase 4). */
  signals?: Record<string, { engaged: number; total: number }>;
}

/** Connection status of the in-process `"memorabilia"` MCP server — whether
    the model can call `memorabilia_search` / `memorabilia_read_item`. Same
    shape as `AdaptivePathwayMcpStatus`. */
export interface MemorabiliaMcpStatus {
  status: string;
  error_message: string | null;
  tool_count: number;
}

/** A single factual-memory item (active proposition), as returned by
    `GET /api/memorabilia/items`
    (`BigTinyV2/daemon/src/routes/memorabilia.rs::list_items`). */
export interface MemorabiliaItem {
  id: string;
  claim: string;
  confidence: number;
  disputed: boolean;
  importance: string;
  urgency: string;
  created_at: string;
}

/** `GET /api/memorabilia/stats` result — counts for the health readout. */
export interface MemorabiliaStats {
  active: number;
  archived: number;
  disputed: number;
  chunks_active: number;
  by_importance: Record<string, number>;
  /** Extraction progress. Absent from engines before 2.4.1. */
  extraction?: {
    /** Active chunks still waiting to be turned into facts. */
    pending: number;
    last_extracted_at: string | null;
    last_failure_at: string | null;
    last_failure: string | null;
  };
}

// --- Chat / ACP (Phase 2) --- mirrors src-tauri/src/commands SessionInfo + events

export interface SessionInfo {
  session_id: string;
  cwd: string;
  /** `null` when the chat's card's model has no reasoning control, or its
      ladder isn't detected yet (see `bigtiny::effort`). */
  thinking_effort: ThinkingEffort | null;
  /** True when `cwd` is a private per-chat folder (no explicit working
      directory chosen) — the chat header renders this as "thought partner"
      rather than a folder pill. Mirrors `SessionInfo.is_default_folder` in
      commands/session/crud.rs. */
  is_default_folder: boolean;
  /** The Kitty provider profile id and model this session was pinned to at
      birth. `newSession` must copy these into `sessionProviderId` /
      `sessionModelId`, or `refreshProvider` falls back to whichever profile
      holds the global `active` flag and the chat silently follows the default
      provider — see the Rust field's doc comment. `null` for session-info
      results that carry no pin (resume/fork). */
  provider_id: string | null;
  model_id: string | null;
  /** A resumed chat's transcript as `{event, payload}` pairs in the shapes a
      live turn emits; applied by the same handlers, in one store write. */
  replay?: { event: string; payload: unknown }[];
  /** A resumed chat: whether Kitty has a turn running in it right now. */
  busy?: boolean;
}

export interface EffortOption {
  name: string;
  value: string;
  /** Stars the picker draws: level i of the ascending ladder is i stars,
      Off is 0. */
  stars: number;
}

/** A chat's reasoning effort, resolved against the chat's own card. */
export interface ThinkingEffort {
  current_value: string;
  /** Off first when offered, then the ladder lowest to highest. */
  options: EffortOption[];
  /** Stars on the top level (the ladder's length). */
  max_stars: number;
  can_disable: boolean;
}

/** Raw ACP tool-call `update` object (shape varies; read defensively).
    Confirmed live: `tool_call` carries title + rawInput; `tool_call_update`
    carries status + content + rawOutput; later updates may omit title/status. */
export interface ToolCallUpdate {
  toolCallId?: string;
  title?: string;
  kind?: string;
  status?: string;
  rawInput?: unknown;
  rawOutput?: unknown;
  content?: unknown;
  [key: string]: unknown;
}

export interface TextDeltaEvent {
  session_id: string;
  text: string;
}

/** `chat://user-message`: a (replayed) user turn, as typed, with the chips of
    what it carried. */
export interface UserMessageEvent extends TextDeltaEvent {
  attachments?: { name: string; kind: 'file' | 'document' | 'image' | 'debate' }[];
}

export interface ToolCallEvent {
  session_id: string;
  phase: 'tool_call' | 'tool_call_update';
  update: ToolCallUpdate;
}

export interface MemoryRecallSubsystem {
  status: 'injected' | 'seeded' | 'empty' | 'timed_out' | 'paused' | 'disabled' | string;
  text?: string | null;
  item_count?: number;
}

export interface MemoryRecallTrace {
  status: 'injected' | 'unchanged' | 'empty' | 'timed_out' | 'paused' | string;
  duration_ms?: number;
  pathway?: MemoryRecallSubsystem;
  memorabilia?: MemoryRecallSubsystem;
  counterpoint?: string | null;
  preflight?: string | null;
  combined_block?: string | null;
}

export interface MemoryRecallEvent {
  session_id: string;
  recall: MemoryRecallTrace;
}

export interface SessionTitleEvent {
  session_id: string;
  title: string;
}

export interface CompleteEvent {
  session_id: string;
  result: {
    stopReason?: string;
    /** Confirmed ACP `session/prompt` result shape (docs/acp-protocol.md).
        `cacheReadTokens`/`cacheCreationTokens` are absent entirely (not 0)
        for providers/models that don't report prompt-cache stats. */
    usage?: {
      totalTokens?: number;
      inputTokens?: number;
      outputTokens?: number;
      cacheReadTokens?: number;
      cacheCreationTokens?: number;
    };
    /** BigTiny's `llm_timing` SSE event, folded in by stream.rs — metrics for
        whichever LLM call in the turn produced the final visible text. */
    timing?: {
      ttfbMs?: number;
      ttftMs?: number;
      generationMs?: number;
      /** Generation speed for that call, computed by the daemon. Not derived
          here: the browser's own wall clock covers the whole turn (context
          building, memory recall, every tool call), which is a different span
          from the one the token count describes. */
      tokensPerSecond?: number;
      totalTokens?: number;
    };
  };
}

export interface ChatErrorEvent {
  session_id: string;
  message: string;
  error_type?: string; // "context_exceeded" | "insufficient_credits" | "other"
}

/** BigTiny's background context-compaction pass completed for this session
    (see `bigtiny/agent/compaction.py`). Delivered via a post-turn stats
    poll (`stream::poll_compaction_status`), not pushed live — the pass
    runs fire-and-forget after the turn's own SSE stream usually already
    closed, so it typically lands a few seconds after `chat://complete`. */
export interface CompactionEvent {
  session_id: string;
  compacted_through_rowid?: number;
  memory_slots?: {
    new_constraints?: string[];
    new_decisions?: string[];
    new_completions?: string[];
    current_state?: string;
  } | null;
  content?: string;
}

// --- Sessions / filesystem (Phase 4) ---

/** Mirrors src-tauri PathInfo. */
export interface PathInfo {
  path: string;
  name: string;
  is_dir: boolean;
  exists: boolean;
}

/** Mirrors `commands::file::StagedAttachment` — one attached path after
    staging. `path` is what the model is told about: the original when the tool
    plugins could already reach it, otherwise a copy inside the session's
    working directory. */
export interface StagedAttachment {
  original_path: string;
  path: string;
  name: string;
  staged: boolean;
}

/** Mirrors `commands::file::FileEntry` — one file (or, as of release-fixes-2,
    subfolder) from a `list_directory` disk-scan (Artifacts pane, Round-7
    item 5). */
export interface FileEntry {
  name: string;
  path: string;
  size: number;
  modified: number;
  is_dir: boolean;
}

/** Mirrors `commands::file::OutputSnapshotEntry` — a top-level `outputs` entry
    whose `size`/`modified` aggregate its whole subtree, for the turn before/after
    diff. `modified` is epoch **milliseconds** (unlike `FileEntry`'s seconds), so
    a nested or same-second edit still registers as a change. Never displayed. */
export interface OutputSnapshotEntry {
  name: string;
  path: string;
  size: number;
  modified: number;
  is_dir: boolean;
}

export interface OverlayPromptRequest {
  text: string;
  images?: { mime: string; data_url: string }[];
  attached_paths?: string[];
  documents?: { label: string; content: string; pinned?: boolean }[];
  provider_id?: string | null;
  thinking_effort?: string | null;
  cwd?: string | null;
  debate?: boolean | null;
  /** A cartridge command: `text` is what follows it. */
  cartridge?: { command: string } | null;
  tidy?: boolean | null;
  schedule?: boolean | null;
  ssh?: boolean | null;
  raw_prompt?: string | null;
}

export interface OverlayHitRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface OverlayDrainResult {
  events: { event: string; payload: unknown }[];
  busy: boolean;
}

/** Parsed from a raw ACP `session/list` entry. */
export interface SessionSummary {
  sessionId: string;
  title: string;
  cwd: string;
  updatedAt: string;
  messageCount?: number;
  providerId?: string;
  modelId?: string;
  /** The matching text, for a full-text search hit. */
  snippet?: string | null;
}

/** Parse a raw session/list object (see docs/acp-protocol.md) defensively. */
export function parseSession(raw: Record<string, unknown>): SessionSummary {
  const meta = (raw._meta as Record<string, unknown>) ?? {};
  return {
    sessionId: String(raw.sessionId ?? ''),
    title: String(raw.title ?? 'New Chat'),
    cwd: String(raw.cwd ?? ''),
    updatedAt: String(raw.updatedAt ?? ''),
    messageCount: typeof meta.messageCount === 'number' ? meta.messageCount : undefined,
    providerId: typeof meta.providerId === 'string' ? meta.providerId : undefined,
    modelId: typeof meta.modelId === 'string' ? meta.modelId : undefined,
  };
}

/** What a chat's model calls add up to (`chat_usage`). */
export interface ChatUsage {
  calls: number;
  prompt_tokens: number;
  completion_tokens: number;
  cache_read_tokens: number;
  /** Prompt tokens of the calls that reported their cache use. */
  cache_reported_prompt_tokens: number;
  cost_usd: number;
  /** Calls priced from OpenRouter's price list, not by the provider. */
  estimated_calls: number;
  /** Calls with no known price, such as a self-hosted model's. */
  unpriced_calls: number;
}
