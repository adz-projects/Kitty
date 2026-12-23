// Curated models offered in the first-run wizard and Settings → Helper Models.
//
//   • embedding — EmbeddingGemma 2, a LiteRT-LM bundle (both platforms; the
//     vector space the memory engines share).
//   • chat — the summarizer, a GGUF run by llama.cpp on Windows only (Android
//     summarizes with the chat's or a chosen model, so it downloads only the
//     embedding model).
//
// Repos/filenames are case-sensitive and verified against huggingface.co at the
// time of writing — record changes in docs/ANDROID.md §9.

export interface CuratedModel {
  /** Hugging Face repo, `owner/name`. */
  repo: string;
  /** Exact filename in that repo (`.litertlm` or `.gguf`). */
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
   * Only usable on desktop. The summarizer runs on llama.cpp on Windows only —
   * Android offloads compaction to the remote chat model, so no
   * generative model runs on the phone. Such models must not be offered for
   * download on Android (Settings or the wizard).
   */
  desktopOnly?: boolean;
}

/** Curated models offered on the current platform — drops desktop-only models
    (the Windows summarizer) on Android. */
export const curatedModelsFor = (android: boolean): CuratedModel[] =>
  CURATED_MODELS.filter((m) => !(android && m.desktopOnly));

export const CURATED_MODELS: CuratedModel[] = [
  {
    // LFM3 1.7B, Liquid AI's own 4-bit build. The Rust side pins the download
    // to one revision and hash (`models::PINNED_MODELS`) and fetches the
    // DFlash2 drafter (0.23 GB of the size) after it, under the same id.
    repo: 'LiquidAI/LFM3-1.7B-GGUF',
    file: 'LFM3-1.7B-QAD-Q4_0.gguf',
    label: 'LFM3 · 1.7B',
    blurb:
      'Windows only. Summarizes long chats and writes chat titles on this computer, on its graphics card when it has one. LFM Open License v1.0: free for personal use and for organizations under $10M a year in revenue.',
    size_gb: 1.28,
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
