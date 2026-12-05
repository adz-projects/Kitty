// Feature detection for vision-capable (image-accepting) models. The backend
// exposes no reliable per-model capability signal for this, so, same as
// reasoning_models.ts, this is a name-pattern heuristic — re-verify on model
// updates.
//
// Deliberately conservative: an unrecognized model defaults to "no vision"
// rather than "assume vision," since the failure mode of wrongly allowing an
// attach is a wasted/failed turn, while the failure mode of wrongly blocking
// one is just having to skip the attachment. Patterns cover the vision-capable
// model families in common use; text-only variants within an otherwise
// vision-capable family (e.g. `-mini` reasoning models that drop vision) are
// carved out via NON_VISION_OVERRIDES.

const VISION_PATTERNS: RegExp[] = [
  /gpt-4o/i,
  /gpt-4\.1/i,
  /gpt-4-turbo/i,
  /gpt-4-vision/i,
  /gpt-5/i,
  /\bo1\b/i,
  /\bo3\b/i,
  /\bo4\b/i,
  /claude-3/i,
  /claude-(sonnet|opus|haiku|fable)-([4-9]|\d{2})/i,
  /gemini/i,
  /pixtral/i,
  /llama-3\.2.*vision/i,
  /llama-4/i,
  /qwen.*-?vl/i,
  /qwen2\.5-vl/i,
  /grok-(2-)?vision/i,
  /grok-4/i,
  /llava/i,
  /bakllava/i,
  /moondream/i,
  /minicpm-v/i,
  /internvl/i,
  /phi-3\.5-vision/i,
  /phi-4.*vision/i,
  // Qwen3.6 ships multimodal by default (confirmed via a live server's
  // `/api/tags` reporting `capabilities: ["completion", "multimodal"]` for
  // "Qwen3.6-27B-..."). Unlike earlier Qwen3.x releases (`qwen3:4b` etc. are
  // still text-only, hence not matched by the generic `qwen.*-?vl` pattern
  // above), it dropped the separate "-VL" suffix naming convention those
  // patterns rely on, so it needs its own explicit entry.
  /qwen3\.6/i,
  // Qwen4 is natively multimodal (a llama-server reports
  // `input_modalities: ["text","image","video"]` for `qwen4-35b-a3b`).
  /qwen-?4/i,
];

const NON_VISION_OVERRIDES: RegExp[] = [/o1-mini/i, /o3-mini/i, /o4-mini/i];

/** True if the model name suggests it accepts image content blocks. */
export function supportsImages(model: string | null | undefined): boolean {
  if (!model) return false;
  if (NON_VISION_OVERRIDES.some((re) => re.test(model))) return false;
  return VISION_PATTERNS.some((re) => re.test(model));
}

/** Whether the user may attach images, resolving every source of evidence.
 *
 * Use this, not `supportsImages`, anywhere a decision is made about what the
 * *user* may attach.
 *
 * `detected` is the backend's verdict (`ProviderView.accepts_images`), read
 * from what the provider says about itself — Ollama's `/api/show`
 * `capabilities`, OpenRouter's `architecture.input_modalities`. It is
 * deliberately tri-state: `null` means nobody asked or nobody answered, which
 * is not the same as a reported "no".
 *
 * Precedence, and why:
 *   1. The manual override wins. The user ticked a box; respect it.
 *   2. Then detection, **including a definite `false`**. A provider reporting
 *      its own capabilities is better evidence than a regex over its name, so
 *      this may narrow as well as widen — which is the point. A text-only
 *      model with a vision-ish name used to offer an attach button that could
 *      only ever produce a failed turn.
 *   3. Then the name patterns, unchanged, for everything undetectable (a
 *      llama.cpp or LM Studio server exposes no capability field at all).
 */
export function modelAcceptsImages(
  model: string | null | undefined,
  providerOverride: boolean,
  detected?: boolean | null
): boolean {
  if (providerOverride) return true;
  if (detected !== null && detected !== undefined) return detected;
  return supportsImages(model);
}
