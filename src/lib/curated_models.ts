// Curated models offered in the first-run wizard and Settings → Helper Models.
//
// As of the LiteRT migration these are **LiteRT** artifacts, not GGUFs: Kitty's
// local engine is LiteRT (see the repo plan "Replace llama.cpp with LiteRT").
//   • embedding — EmbeddingGemma `.tflite` (both platforms; the shared vector
//     space for adaptive-pathway memory).
//   • chat — the generative summarizer `.litertlm`, run by LiteRT-LM on
//     Windows only (Android offloads compaction to the remote chat model, so it
//     downloads only the embedding model).
//
// Repos/filenames are case-sensitive and verified against huggingface.co at the
// time of writing — record changes in docs/ANDROID.md §9.
//
// The Gemma `tokenizer.json` the embedder needs is **bundled as an app
// resource**, not downloaded here (the LiteRT repo ships only
// `sentencepiece.model`; the canonical `tokenizer.json` is converted/bundled at
// build time). See docs/RELEASE.md.

export interface CuratedModel {
  /** Hugging Face repo, `owner/name`. */
  repo: string;
  /** Exact filename in that repo (`.tflite` or `.litertlm`). */
  file: string;
  label: string;
  blurb: string;
  size_gb: number;
  /** What this model is for — the wizard offers one of each. */
  role: 'chat' | 'embedding';
  /**
   * Repo is gated under a license (e.g. Gemma) and needs an accepted license +
   * an HF access token to download. The wizard/downloader prompts for a token
   * when this is set.
   */
  gated?: boolean;
  /**
   * Only usable on desktop. The generative summarizer runs via LiteRT-LM on
   * Windows only — Android offloads compaction to the remote chat model, so no
   * generative model runs on the phone. Such models must not be offered for
   * download on Android (Settings or the wizard).
   */
  desktopOnly?: boolean;
}

/** Curated models offered on the current platform — drops desktop-only models
    (the Windows LiteRT-LM summarizer) on Android. */
export const curatedModelsFor = (android: boolean): CuratedModel[] =>
  CURATED_MODELS.filter((m) => !(android && m.desktopOnly));

export const CURATED_MODELS: CuratedModel[] = [
  {
    // LFM3 1.7B (Liquid AI) as a LiteRT-LM bundle with a 32K window. Replaced
    // Gemma 4 E2B, whose compaction replies did not parse
    // (docs/SUMMARIZER_LFM3_PLAN.md). The Rust side pins the download to one
    // revision and hash (`models::PINNED_MODELS`): one person maintains the
    // conversion.
    repo: 'maruel/LFM3-1.7B-LiteRT-INT8-32K',
    file: 'LFM3-1.7B_int8_32k_fp16.litertlm',
    label: 'LFM3 · 1.7B (LiteRT-LM)',
    blurb:
      'Windows only. Summarizes long chats and writes chat titles on this computer. LFM Open License v1.0: free for personal use and for organizations under $10M a year in revenue.',
    size_gb: 1.79,
    role: 'chat',
    desktopOnly: true, // Android summarizes with the chat's (or a chosen) model.
  },
  {
    // EmbeddingGemma 2, text-only, as a LiteRT-LM bundle (model + tokenizer in
    // one file) run by the engine's LiteRT-LM embedding runtime. The generic
    // file runs on CPU anywhere; the repo's per-SoC NPU variants are an
    // optimisation for later. Replaced EmbeddingGemma 1 (`.tflite`), whose
    // vectors barely separated topics (docs/memory-eval/README.md).
    repo: 'litert-community/embeddinggemma-2-text-270m-litert-lm',
    file: 'embeddinggemma-2-text-270m.litertlm',
    label: 'EmbeddingGemma 2 · 270M',
    blurb: 'Gives the memory engine real semantic recall instead of keyword matching.',
    size_gb: 0.16,
    role: 'embedding',
    // Apache 2.0: no licence to accept, no Hugging Face token.
  },
];

export const defaultFor = (role: CuratedModel['role']): CuratedModel | undefined =>
  CURATED_MODELS.find((m) => m.role === role);
