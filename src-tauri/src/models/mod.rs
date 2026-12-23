//! Local GGUF models on disk (docs/ANDROID.md §5).
//!
//! Kitty no longer manages an inference process, so "do we have a model?" is
//! now a filesystem question rather than an HTTP one. This module owns that
//! question and, from Phase 3, the downloader that answers it.
//!
//! Everything here is deliberately free of `AppHandle` so it stays unit
//! testable — the `#[tauri::command]` wrappers in `commands/models.rs` do the
//! event emitting.

pub mod download;
pub mod gguf;

use std::path::{Path, PathBuf};

/// A GGUF present in the models directory.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstalledModel {
    /// File stem — what the UI shows and what config fields refer to.
    pub id: String,
    /// Filename including the `.gguf` extension.
    pub file: String,
    pub path: String,
    pub size_bytes: u64,
}

/// Every `.gguf` in `dir`, sorted by name.
///
/// A missing or unreadable directory yields an empty list rather than an
/// error: "no models yet" is the normal first-run state, not a failure, and
/// the callers (status computation, Settings) all want to render it as such.
/// Partial downloads (`.part`) are skipped — they aren't loadable yet.
pub fn installed_in(dir: &Path) -> Vec<InstalledModel> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<InstalledModel> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.is_file() {
                return None;
            }
            // Recognised local-model artifacts: `.gguf` is the summarizer's
            // (llama.cpp); `.tflite`/`.litertlm`/`.task` are LiteRT's. The
            // Gemma `tokenizer.json` lives here too but is not a model (see
            // [`tokenizer_path`]), and `.part`/`.part.meta` are not finished
            // yet.
            let ok = path.extension().is_some_and(|x| {
                ["gguf", "tflite", "litertlm", "task"]
                    .iter()
                    .any(|e| x.eq_ignore_ascii_case(e))
            });
            if !ok {
                return None;
            }
            Some(InstalledModel {
                id: path.file_stem()?.to_string_lossy().into_owned(),
                file: path.file_name()?.to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                size_bytes: e.metadata().map(|m| m.len()).unwrap_or(0),
            })
        })
        .collect();
    out.sort_by_key(|m| m.id.to_lowercase());
    out
}

/// Every GGUF in the app's models directory.
pub fn installed() -> Vec<InstalledModel> {
    match crate::config::models_dir() {
        Ok(dir) => installed_in(&dir),
        Err(e) => {
            tracing::warn!("could not resolve the models directory: {e}");
            Vec::new()
        }
    }
}

/// Resolve `name` — a bare id (`Qwen3-Embedding-0.6B-q4_k_m`), a filename, or
/// an absolute path — to a GGUF that actually exists.
///
/// Accepting all three is not sloppiness: config carries ids, the UI carries
/// filenames, and a hand-edited config or a dev override carries a full path.
/// Rejecting two of the three would fail in a way that reads as "the model is
/// missing" when it's really "the string was spelled differently".
pub fn resolve_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let as_path = Path::new(name);
    if as_path.is_absolute() {
        return as_path.is_file().then(|| as_path.to_path_buf());
    }
    installed_in(dir)
        .into_iter()
        .find(|m| m.id.eq_ignore_ascii_case(name) || m.file.eq_ignore_ascii_case(name))
        .map(|m| PathBuf::from(m.path))
}

/// Where the Gemma tokenizer the EmbeddingGemma embedder needs is downloaded
/// from, alongside the model (decision #77). The LiteRT model repo ships
/// only a SentencePiece model; the canonical `tokenizer.json` is in Google's
/// own repo, gated under the same licence, so the same token fetches both.
pub const TOKENIZER_REPO: &str = "google/embeddinggemma-300m";
pub const TOKENIZER_FILE: &str = "tokenizer.json";

/// The downloaded Gemma tokenizer, if it is there.
pub fn tokenizer_path() -> Option<PathBuf> {
    let path = crate::config::models_dir().ok()?.join(TOKENIZER_FILE);
    path.is_file().then_some(path)
}

/// Whether this build can run EmbeddingGemma 1. The Android app no longer
/// carries its runtime (12.5 MB for a model only an old install still has).
const RUNS_TFLITE: bool = !cfg!(target_os = "android");

/// Whether `file` is an EmbeddingGemma `.tflite`, the one that needs the
/// tokenizer beside it. A `.litertlm` bundle (EmbeddingGemma 2) carries its
/// own tokenizer.
pub fn needs_tokenizer(file: &str) -> bool {
    let f = file.to_ascii_lowercase();
    f.contains("embeddinggemma") && f.ends_with(".tflite")
}

/// The EmbeddingGemma 1 `.tflite` an install from before EmbeddingGemma 2 has
/// on disk. Used only as a stand-in while the configured model is not
/// downloaded yet, so memory keeps working across the upgrade instead of
/// switching off until the user downloads the new model.
pub const LEGACY_EMBEDDING_FILE: &str = "embeddinggemma-300M_seq256_mixed-precision.tflite";

/// The embedding model the engine should load for the configured `name`, and
/// whether it can: the configured file when it is on disk; else, only when
/// `name` is the default (the upgrade from EmbeddingGemma 1, whose config the
/// migration repointed), the legacy EmbeddingGemma 1 file if that is on disk;
/// then, for a `.tflite`, only with the tokenizer there too. `None` means the
/// engine runs without semantic embeddings (memory off). A missing model the
/// user chose themselves never silently becomes EmbeddingGemma 1. On Android a
/// `.tflite` is never ready ([`RUNS_TFLITE`]), so Settings offers the download.
pub fn embedding_model_ready(name: &str) -> Option<PathBuf> {
    let path = resolve(name).or_else(|| {
        if !name
            .trim()
            .eq_ignore_ascii_case(crate::config::DEFAULT_EMBEDDING_GGUF)
        {
            return None;
        }
        let fallback = resolve(LEGACY_EMBEDDING_FILE)?;
        tracing::info!(
            configured = %name,
            "embedding model not downloaded yet; using the EmbeddingGemma 1 file meanwhile"
        );
        Some(fallback)
    })?;
    let file = path.file_name()?.to_string_lossy().into_owned();
    if needs_tokenizer(&file) && !(RUNS_TFLITE && tokenizer_path().is_some()) {
        return None;
    }
    Some(path)
}

/// A summarizer model Kitty used before. An install that has one keeps using
/// it until the current one is downloaded ([`summarizer_model_ready`]).
pub struct LegacySummarizer {
    pub file: &'static str,
    pub label: &'static str,
}

/// Newest first. Both run on LiteRT-LM inside the engine; the current model
/// runs on llama.cpp.
pub const LEGACY_SUMMARIZERS: &[LegacySummarizer] = &[
    LegacySummarizer {
        file: "LFM3-1.7B_int8_32k_fp16.litertlm",
        label: "The previous LFM3",
    },
    LegacySummarizer {
        file: "gemma-4-E2B-it.litertlm",
        label: "Gemma 4 E2B",
    },
];

/// The previous summarizer `file` is, if it is one.
pub fn legacy_summarizer(file: &str) -> Option<&'static LegacySummarizer> {
    LEGACY_SUMMARIZERS
        .iter()
        .find(|m| m.file.eq_ignore_ascii_case(file))
}

/// LFM3's DFlash2 drafter, which the engine loads beside the model on a GPU
/// to write about a third faster. Downloaded with the model; the model works
/// without it.
pub const SUMMARIZER_DRAFT_REPO: &str = "LiquidAI/LFM3-1.7B-DFlash2-GGUF";
pub const SUMMARIZER_DRAFT_FILE: &str = "LFM3-1.7B-DFlash2-Q4_0.gguf";

/// The drafter for the summarizer `model` file, when it is on disk.
pub fn summarizer_draft(model: &Path) -> Option<PathBuf> {
    if !needs_draft(&model.file_name()?.to_string_lossy()) {
        return None;
    }
    resolve(SUMMARIZER_DRAFT_FILE)
}

/// Whether `file` is the model the drafter was made for.
pub fn needs_draft(file: &str) -> bool {
    file.eq_ignore_ascii_case(crate::config::DEFAULT_SUMMARIZER_GGUF)
}

/// A download held to one exact file: a repo revision and the file's hash, so
/// a later upload under the same name never reaches users unchecked.
pub struct PinnedModel {
    pub repo: &'static str,
    pub file: &'static str,
    pub rev: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

/// Every pinned model. `commands::download_model` applies the pin whatever
/// the webview asks for.
pub const PINNED_MODELS: &[PinnedModel] = &[
    // LFM3 1.7B and its drafter, both Liquid AI's own. LFM Open License v1.0.
    PinnedModel {
        repo: "LiquidAI/LFM3-1.7B-GGUF",
        file: "LFM3-1.7B-QAD-Q4_0.gguf",
        rev: "cd0c74c575b5c416f3011b5b4c298077f26ca8c2",
        sha256: "43a7d09a0e9cba91b63eb7052488b9564569bddfd65754d2e426465e572a7452",
        size: 1_049_615_680,
    },
    PinnedModel {
        repo: SUMMARIZER_DRAFT_REPO,
        file: SUMMARIZER_DRAFT_FILE,
        rev: "d061c25fbbc1c516a1e0ff077e0195bf860d2277",
        sha256: "21f902addbb3c402f022a63fc2b06f94393eccc091de3c9da7f61451ddd63707",
        size: 231_948_000,
    },
];

/// The pin for `repo`/`file`, if it has one.
pub fn pinned(repo: &str, file: &str) -> Option<&'static PinnedModel> {
    PINNED_MODELS
        .iter()
        .find(|p| p.repo.eq_ignore_ascii_case(repo.trim_matches('/')) && p.file == file)
}

/// The summarizer model the engine should load for the configured `name`:
/// that file when it is on disk; else, only when `name` is the default, a
/// previous default that is on disk, so summarizing stays on this computer
/// across the upgrade until the new model is downloaded. `None`: no local
/// summarizer; the chat's (or the chosen) model summarizes.
pub fn summarizer_model_ready(name: &str) -> Option<PathBuf> {
    resolve(name).or_else(|| {
        if !name
            .trim()
            .eq_ignore_ascii_case(crate::config::DEFAULT_SUMMARIZER_GGUF)
        {
            return None;
        }
        let (label, fallback) = LEGACY_SUMMARIZERS
            .iter()
            .find_map(|m| Some((m.label, resolve(m.file)?)))?;
        tracing::info!(
            configured = %name,
            "summarizer model not downloaded yet; using {label} meanwhile"
        );
        Some(fallback)
    })
}

/// [`resolve_in`] against the app's models directory.
pub fn resolve(name: &str) -> Option<PathBuf> {
    match crate::config::models_dir() {
        Ok(dir) => resolve_in(&dir, name),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(dir: &Path, name: &str, bytes: usize) {
        std::fs::write(dir.join(name), vec![0u8; bytes]).unwrap();
    }

    #[test]
    fn only_the_tflite_embedder_needs_a_tokenizer() {
        assert!(needs_tokenizer(
            "embeddinggemma-300M_seq256_mixed-precision.tflite"
        ));
        assert!(!needs_tokenizer("embeddinggemma-2-text-270m.litertlm"));
        assert!(!needs_tokenizer("gemma-4-E2B-it.litertlm"));
    }

    /// The current model's pins and the names the rest of the app uses for the
    /// two files must stay in step, or the download is not checked at all.
    #[test]
    fn the_summarizer_and_its_drafter_are_pinned() {
        for file in [
            crate::config::DEFAULT_SUMMARIZER_GGUF,
            SUMMARIZER_DRAFT_FILE,
        ] {
            let pin = PINNED_MODELS.iter().find(|p| p.file == file).expect(file);
            assert!(pinned(pin.repo, file).is_some());
            assert_eq!(pin.sha256.len(), 64);
        }
        assert!(needs_draft(crate::config::DEFAULT_SUMMARIZER_GGUF));
        assert!(!needs_draft(LEGACY_SUMMARIZERS[0].file));
        assert!(legacy_summarizer("GEMMA-4-E2B-it.litertlm").is_some());
    }

    #[test]
    fn a_missing_directory_is_empty_not_an_error() {
        assert!(installed_in(Path::new("no-such-dir-anywhere")).is_empty());
    }

    #[test]
    fn only_gguf_files_count_and_they_come_back_sorted() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "zeta.gguf", 3);
        touch(dir.path(), "Alpha.gguf", 5);
        touch(dir.path(), "notes.txt", 1);
        std::fs::create_dir(dir.path().join("subdir.gguf")).unwrap();

        let found = installed_in(dir.path());
        let ids: Vec<&str> = found.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["Alpha", "zeta"]);
        assert_eq!(found[0].size_bytes, 5);
    }

    /// A half-finished download must not read as an installed model — the
    /// engine would try to load it and fail in a much more confusing way.
    #[test]
    fn partial_downloads_are_not_installed_models() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "model.gguf.part", 9);
        assert!(installed_in(dir.path()).is_empty());
    }

    #[test]
    fn resolve_accepts_an_id_a_filename_or_an_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "Qwen3-Embedding-0.6B-q4_k_m.gguf", 1);

        assert!(resolve_in(dir.path(), "Qwen3-Embedding-0.6B-q4_k_m").is_some());
        assert!(resolve_in(dir.path(), "Qwen3-Embedding-0.6B-q4_k_m.gguf").is_some());
        let abs = dir.path().join("Qwen3-Embedding-0.6B-q4_k_m.gguf");
        assert!(resolve_in(dir.path(), &abs.to_string_lossy()).is_some());

        assert!(resolve_in(dir.path(), "something-else").is_none());
        assert!(resolve_in(dir.path(), "  ").is_none());
    }

    /// Windows paths are case-insensitive and users retype these by hand.
    #[test]
    fn resolution_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "LFM2.5-1.2B-Instruct-Q4_K_M.gguf", 1);
        assert!(resolve_in(dir.path(), "lfm2.5-1.2b-instruct-q4_k_m").is_some());
    }
}
