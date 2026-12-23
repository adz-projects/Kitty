//! Kitty's half of the `BIGTINY_*` environment contract.
//!
//! Kitty never writes a `--config` YAML for the daemon, so this is the *only*
//! channel these settings reach it by. The daemon's half is
//! `bigtiny2::env_contract::apply_env_overrides`; the two must stay in
//! lockstep, and a variable set here that isn't read there (or vice versa) is
//! silently ignored rather than reported.
//!
//! **Built as pairs rather than applied to a `Command`, because there are two
//! hosts.** Desktop spawns the daemon and passes these as child-process env
//! (`bigtiny_proc::spawn`). Android links the daemon in and has no child to
//! configure, so it sets the same pairs on its *own* process before calling
//! `bigtiny2::run` (`bigtiny_embedded::start`). Returning data keeps one
//! definition serving both; two copies of a ~40-variable list would drift on
//! the first change and fail as a silently-unapplied setting.

/// Every saved setting the daemon only reads when it starts.
///
/// Read from config in one place so the two things that need it can't drift:
/// the spawn itself (`bigtiny_v2::locate` / `bigtiny_embedded::start`, via
/// [`daemon_env`]) and `engine_restart`, which compares snapshots to decide
/// whether a saved change still needs a daemon restart to take effect. A field
/// added here is automatically part of that comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnSnapshot {
    /// Launch command and arguments. Only meaningful on desktop, where a
    /// daemon may have to be spawned.
    pub command: String,
    pub args: Vec<String>,
    pub summarizer: crate::config::SummarizerSettings,
    pub token_management: crate::config::TokenManagementSettings,
    pub memory: crate::config::MemorySettings,
    pub specialists: crate::config::SpecialistSettings,
    /// The embedding model both memory engines use. Whether each engine runs
    /// is not a spawn setting: it is applied live, per app
    /// (`lifecycle::memory`).
    pub pathway_embedding_model: String,
}

impl SpawnSnapshot {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Self {
            command: cfg.bigtiny_command.clone(),
            args: cfg.bigtiny_args.clone(),
            summarizer: cfg.summarizer.clone(),
            token_management: cfg.token_management.clone(),
            memory: cfg.memory.clone(),
            specialists: cfg.specialists.clone(),
            pathway_embedding_model: cfg.adaptive_pathway_embedding_model.clone(),
        }
    }
}

/// Locate the bundled LiteRT resources (Gemma `tokenizer.json` + the runtime
/// DLLs) and return `(tokenizer_path, litert_lib_dir)`.
///
/// **The nuance that broke 0.7.0/0.7.1's first cut of this**: Tauri's
/// `resource_dir()` on Windows resolves to the **executable's own directory**,
/// not an `<exe_dir>/resources` subfolder — see
/// `tauri_utils::platform::resource_dir_from`, which special-cases
/// `cfg!(target_os = "windows")` to just return `exe_dir`. But
/// `bundle.resources` entries in `tauri.conf.json` are declared as
/// `"resources/libLiteRt.dll"` etc. (matching this repo's `src-tauri/resources/`
/// source layout), and NSIS preserves that relative path, so the files
/// actually land at `<exe_dir>/resources/*.dll` on disk. Joining a **bare**
/// filename onto `resource_dir()` therefore looked in `<exe_dir>` itself —
/// once removed from where the DLLs really are — silently found nothing, and
/// the daemon shipped with no tokenizer and a `PATH` entry pointing at the
/// wrong directory, hence the "litert-lm.dll was not found" popup even though
/// the DLL was sitting right there in `resources/`.
///
/// The fix is to join the **same relative path this crate declared in
/// `bundle.resources`** (`"resources"`), not a bare filename — mirroring what
/// `app.path().resolve("resources/…", BaseDirectory::Resource)` would do.
///
/// On Android, `resource_dir()` returns a `asset://` URI, not a filesystem
/// path, so `is_file()` is false and the tokenizer path comes back empty
/// (`daemon_env` then falls back to the models dir — the `.so` there comes
/// from the APK `jniLibs`, not from here).
pub fn locate_litert_resources(app: &tauri::AppHandle) -> (String, String) {
    use tauri::Manager;
    match app.path().resource_dir() {
        Ok(exe_or_resource_dir) => {
            // See the doc comment above: on Windows this is the exe's own
            // directory, and the bundled resources actually live one level
            // down, at the same relative path they were declared with.
            let res = exe_or_resource_dir.join("resources");
            let tok = res.join("tokenizer.json");
            let tok = if tok.is_file() {
                tok.to_string_lossy().into_owned()
            } else {
                String::new()
            };
            (tok, res.to_string_lossy().into_owned())
        }
        Err(_) => (String::new(), String::new()),
    }
}

/// Every `BIGTINY_*` variable the daemon should see, in a stable order.
///
/// `secret` and `encryption_key` are separate parameters rather than config
/// fields because they have different lifetimes and sources: the secret is
/// regenerated every launch, while the encryption key is stable across
/// restarts (rotating it would make previously-encrypted rows in BigTiny's
/// own DB undecryptable).
pub fn daemon_env(
    secret: &str,
    encryption_key: &str,
    snap: &SpawnSnapshot,
    // Absolute path to the bundled Gemma `tokenizer.json`, resolved by the
    // caller from `resource_dir()` (it ships as an app resource, not in the
    // models dir). Empty falls back to `models::resolve("tokenizer.json")` so a
    // dev run that dropped the file into the models dir still works.
    tokenizer_path: &str,
) -> Vec<(String, String)> {
    let SpawnSnapshot {
        summarizer,
        token_management,
        memory,
        specialists,
        pathway_embedding_model,
        ..
    } = snap;
    // Memorabilia reuses the same shared EmbeddingGemma model the LiteRT block
    // below resolves for pathway, so there's nothing model-shaped to pass for it.
    let b = |v: bool| if v { "true" } else { "false" }.to_string();
    let mut env: Vec<(String, String)> = vec![
        ("BIGTINY_SECRET".into(), secret.to_string()),
        ("BIGTINY_ENCRYPTION_KEY".into(), encryption_key.to_string()),
        // Compaction itself, always on. This used to carry "the local model
        // is chosen and on disk", but the engine reads it as "compact at
        // all": without a local model (Android, or before the download)
        // compaction never ran, rather than running on the chat's provider.
        // Whether a local leg exists is the model path below; which model an
        // app summarizes with is its own choice (`/api/apps/me/summarizer-model`).
        ("BIGTINY_SUMMARIZER__ENABLED".into(), b(true)),
        // Delegate limits. Env rather than a live route because the denylist is
        // a spend guard, and one a running daemon could be talked out of over
        // HTTP would be a weaker one — a change takes effect on the next start,
        // which the engine-restart banner already surfaces.
        (
            "BIGTINY_AGENT__SUBAGENT_MODEL_DENY".into(),
            specialists.model_deny.join(","),
        ),
        (
            "BIGTINY_AGENT__SPECIALIST_TIMEOUT_SECS".into(),
            specialists.timeout_secs.to_string(),
        ),
        (
            "BIGTINY_AGENT__MAX_CONCURRENT_SPECIALISTS".into(),
            specialists.max_concurrent.to_string(),
        ),
        (
            "BIGTINY_TOKEN_MANAGEMENT__MAX_CONTEXT_TOKENS".into(),
            token_management.max_context_tokens.to_string(),
        ),
        (
            "BIGTINY_TOKEN_MANAGEMENT__MAX_LIVE_TAIL_TOKENS".into(),
            token_management.max_live_tail_tokens.to_string(),
        ),
        (
            "BIGTINY_TOKEN_MANAGEMENT__MESSAGE_MASK_HEAD_LINES".into(),
            token_management.message_mask_head_lines.to_string(),
        ),
        (
            "BIGTINY_TOKEN_MANAGEMENT__MESSAGE_MASK_TAIL_LINES".into(),
            token_management.message_mask_tail_lines.to_string(),
        ),
        // No `BIGTINY_PATHWAY__ENABLED` / `BIGTINY_MEMORABILIA__ENABLED`: those
        // only set the daemon-wide *default* for apps that never chose, and
        // Kitty always chooses, per app, live (`lifecycle::memory`). Sending
        // them would hand every other app Kitty's toggles as its default.
    ];

    // Model paths are resolved here rather than in the daemon, so the daemon
    // never needs to know where Kitty keeps models. An unresolvable name
    // yields an empty value, which the daemon reads as "that slot is
    // unconfigured" — chat falls back to the active provider, embeddings to
    // lexical hashing. Both are degradations, neither is an error.
    // Resolved host-side because the daemon has no idea where Kitty keeps
    // models. `summarizer.model` names the summarizer's `.gguf`;
    // `pathway_embedding_model` names the EmbeddingGemma `.tflite`; the Gemma
    // `tokenizer.json` is a bundled resource placed in the models dir. An empty
    // value means that slot is unconfigured, which the daemon degrades on
    // (embeddings -> lexical hashing, summarizer -> remote session model) rather
    // than failing to start. How llama.cpp runs (window, device) is the
    // engine's to choose.
    // The configured embedding model, or the EmbeddingGemma 1 file while the
    // configured one is not downloaded yet; empty when neither is usable.
    let embed_model = crate::models::embedding_model_ready(pathway_embedding_model)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The tokenizer downloaded with the model (decision #77); a bundled copy
    // (an older install's, or a dev run's) only when there is none.
    let tokenizer = crate::models::tokenizer_path()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| tokenizer_path.trim().to_string());
    // Sent only when the local summarizer is switched on: the engine loads
    // whatever model it is given, so a path sent with the switch off kept the
    // model resident (RAM or VRAM) for nothing.
    let summarizer_model = summarizer
        .enabled
        .then(|| crate::models::summarizer_model_ready(&summarizer.model))
        .flatten();
    // A `.gguf` runs on llama.cpp, a previous model's `.litertlm` on LiteRT.
    let (summarizer_gguf, summarizer_litertlm) = match summarizer_model {
        Some(p)
            if p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("gguf")) =>
        {
            (Some(p), None)
        }
        other => (None, other),
    };
    let text = |p: Option<std::path::PathBuf>| {
        p.map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let summarizer_draft = text(
        summarizer_gguf
            .as_deref()
            .and_then(crate::models::summarizer_draft),
    );
    let (summarizer_gguf, summarizer_litertlm) = (text(summarizer_gguf), text(summarizer_litertlm));
    // EmbeddingGemma 1's runtime, desktop only. Bare filename: loaded via
    // `Library::from_path`, which the OS resolves to the daemon's own
    // directory, where it is bundled.
    let lib_name = if cfg!(target_os = "android") {
        ""
    } else {
        "libLiteRt.dll"
    };
    // The LiteRT-LM runtime: EmbeddingGemma 2's `.litertlm` bundle and the
    // local summarizer both run on it. Shipped under its own name (an older,
    // incompatible `litert-lm.dll` used to sit beside it). Bare filename,
    // resolved like `lib_name` above, and on Android from the APK's `jniLibs`.
    let embed_lib_name = if cfg!(target_os = "android") {
        "liblitert-lm.so"
    } else {
        "litert-lm-embed.dll"
    };
    // `embedding_model_ready` already required the tokenizer for a `.tflite`.
    // On whenever a LiteRT model is usable: the engine starts a previous
    // summarizer (`.litertlm`) only with LiteRT on, so tying it to the
    // embedding model alone sent compaction to the chat's provider whenever
    // EmbeddingGemma was not downloaded. The embedder checks its own path separately.
    let litert_enabled = !embed_model.is_empty() || !summarizer_litertlm.is_empty();
    if embed_model.is_empty() {
        tracing::info!(
            embedding_model = %pathway_embedding_model,
            "embedding model not found (or a .tflite without its tokenizer.json); local embeddings stay off"
        );
    }

    env.extend([
        ("BIGTINY_LITERT__ENABLED".to_string(), b(litert_enabled)),
        ("BIGTINY_LITERT__LIB_PATH".to_string(), lib_name.to_string()),
        ("BIGTINY_LITERT__EMBED_MODEL_PATH".to_string(), embed_model),
        ("BIGTINY_LITERT__TOKENIZER_PATH".to_string(), tokenizer),
        (
            "BIGTINY_LITERT__EMBED_LIB_PATH".to_string(),
            embed_lib_name.to_string(),
        ),
        (
            "BIGTINY_LITERT__SUMMARIZER_MODEL_PATH".to_string(),
            summarizer_litertlm,
        ),
        ("BIGTINY_LLAMA__MODEL_PATH".to_string(), summarizer_gguf),
        ("BIGTINY_LLAMA__DRAFT_PATH".to_string(), summarizer_draft),
    ]);

    // Set only when configured. Leaving the variable absent (rather than
    // `""`) is what keeps `None` the daemon's genuinely-unset default.
    if let Some(threshold) = memory.bm25_threshold {
        env.push((
            "BIGTINY_MEMORY__BM25_THRESHOLD".to_string(),
            threshold.to_string(),
        ));
    }
    // Where the three bundled tool plugins (`kitty-tools`, `kitty-web`,
    // `kitty-wasm`) should put their caches, and what their path-containment
    // checks treat as "inside home".
    //
    // **Android only, and deliberately so.** Those crates resolve
    // `%USERPROFILE%`/`$HOME`/`dirs::home_dir()` for themselves, which is
    // correct on desktop — and their cache directory
    // (`~/.cache/lean-goose-mcp`) is shared with users' existing cached data
    // and with the retired Python tools, so overriding it there would orphan
    // it. On Android none of those sources answer usefully: the app process
    // has no meaningful `$HOME` (bionic's `getpwuid` reports `/data`) and a
    // working directory of `/`, so every cache landed somewhere unwritable
    // and every containment check compared against the filesystem root.
    //
    // This is the daemon's own default. The daemon gives each app's tool
    // servers a narrower per-app home of its own (`mcp::manager::scoped_env`),
    // handed to in-process servers explicitly as part of their row's env.
    if cfg!(target_os = "android") {
        if let Ok(dir) = crate::config::config_dir() {
            env.push((
                "KITTY_PLUGIN_HOME".to_string(),
                dir.to_string_lossy().into_owned(),
            ));
        }
    }

    // Neither credential may be sent empty, and both hosts now legitimately
    // pass one that way: desktop supplies neither (V2 authenticates per app and
    // owns its own at-rest key), Android supplies a registration token but no
    // encryption key. An empty `BIGTINY_ENCRYPTION_KEY` is a *malformed* key to
    // the daemon and it refuses to start; an empty `BIGTINY_SECRET` would pin a
    // daemon-wide shared secret in place of per-app keys. Both arguments stay
    // in the signature because each host still supplies one of them.
    //
    // Filtered here rather than at the call sites so there is one rule instead
    // of two copies of it — the Android host sets these on its own process, and
    // a `set_var` of an empty value is not the same as leaving it unset.
    env.retain(|(k, v)| {
        !((k == "BIGTINY_SECRET" || k == "BIGTINY_ENCRYPTION_KEY") && v.is_empty())
    });

    env
}

#[cfg(test)]
mod tests {
    use crate::config::SpecialistSettings;

    use super::*;

    /// A model name nothing will ever resolve. `daemon_env` calls
    /// `models::resolve`, which reads the *real* models directory — so a test
    /// using the default summarizer model passes or fails depending on
    /// whether the developer happens to have that GGUF downloaded. Naming a
    /// model that cannot exist is what makes these deterministic.
    const NO_SUCH_MODEL: &str = "test-model-that-is-never-installed";

    /// A snapshot whose models can never resolve (see [`NO_SUCH_MODEL`]).
    fn snap() -> SpawnSnapshot {
        SpawnSnapshot {
            command: String::new(),
            args: Vec::new(),
            summarizer: crate::config::SummarizerSettings {
                model: NO_SUCH_MODEL.to_string(),
                ..Default::default()
            },
            token_management: crate::config::TokenManagementSettings::default(),
            memory: crate::config::MemorySettings::default(),
            specialists: SpecialistSettings::default(),
            pathway_embedding_model: String::new(),
        }
    }

    fn env_of(pairs: &[(String, String)], key: &str) -> Option<String> {
        pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// The secret and the encryption key are the two values that must reach
    /// the daemon or nothing works: no auth, and no decryptable provider
    /// keys.
    #[test]
    fn the_credentials_are_always_present() {
        let sn = snap();
        let e = daemon_env("sec", "enc", &sn, "");
        assert_eq!(env_of(&e, "BIGTINY_SECRET").as_deref(), Some("sec"));
        assert_eq!(env_of(&e, "BIGTINY_ENCRYPTION_KEY").as_deref(), Some("enc"));
    }

    /// Booleans go over as `true`/`false`, which is one of the two forms
    /// `apply_env_overrides` accepts. Rust's `Display` for `bool` happens to
    /// agree, but relying on that coincidence is how `1`/`0` sneaks in later.
    #[test]
    fn booleans_use_the_word_form_the_daemon_parses() {
        let e = daemon_env("", "", &snap(), "");
        for key in ["BIGTINY_SUMMARIZER__ENABLED", "BIGTINY_LITERT__ENABLED"] {
            let v = env_of(&e, key);
            assert!(
                matches!(v.as_deref(), Some("true" | "false")),
                "{key} = {v:?}"
            );
        }
    }

    /// Compaction is always on; without the local model on disk there is
    /// simply no local leg (no model path), and the chat's provider (or the
    /// app's chosen model) summarizes.
    #[test]
    fn compaction_stays_on_without_the_local_model() {
        let mut chosen = snap();
        chosen.summarizer.enabled = true; // `snap()`'s model does not exist
        let e = daemon_env("", "", &chosen, "");
        assert_eq!(
            env_of(&e, "BIGTINY_SUMMARIZER__ENABLED").as_deref(),
            Some("true")
        );
        assert!(env_of(&e, "BIGTINY_LITERT__SUMMARIZER_MODEL_PATH")
            .unwrap_or_default()
            .is_empty());
    }

    /// The memory toggles are applied live, per app, and never set the
    /// daemon-wide default another app would inherit.
    #[test]
    fn the_memory_toggles_are_not_spawn_settings() {
        let e = daemon_env("", "", &snap(), "");
        assert!(env_of(&e, "BIGTINY_PATHWAY__ENABLED").is_none());
        assert!(env_of(&e, "BIGTINY_MEMORABILIA__ENABLED").is_none());
    }

    /// An unresolvable embedding model must leave the LiteRT slot empty and the
    /// engine off — the daemon reads empty as "slot unconfigured" and degrades
    /// (embeddings fall back to lexical hashing), which is the intended
    /// behaviour.
    #[test]
    fn an_unresolvable_model_leaves_the_slot_empty_and_the_engine_off() {
        let sn = snap();
        let e = daemon_env(
            "",
            "",
            &SpawnSnapshot {
                pathway_embedding_model: NO_SUCH_MODEL.to_string(),
                ..sn.clone()
            },
            "",
        );
        assert_eq!(
            env_of(&e, "BIGTINY_LITERT__EMBED_MODEL_PATH").as_deref(),
            Some("")
        );
        assert_eq!(
            env_of(&e, "BIGTINY_LITERT__ENABLED").as_deref(),
            Some("false")
        );
    }

    /// The LiteRT path variables are always sent (even with nothing resolvable),
    /// so a model downloaded later is picked up without the daemon falling back
    /// to its own hardcoded defaults. The `LIB_PATH` bare name is always set.
    #[test]
    fn the_litert_paths_are_sent_even_with_no_model() {
        let sn = snap();
        let e = daemon_env(
            "",
            "",
            &SpawnSnapshot {
                pathway_embedding_model: NO_SUCH_MODEL.to_string(),
                ..sn.clone()
            },
            "",
        );
        assert_eq!(
            env_of(&e, "BIGTINY_LITERT__ENABLED").as_deref(),
            Some("false")
        );
        for key in [
            "BIGTINY_LITERT__LIB_PATH",
            "BIGTINY_LITERT__EMBED_MODEL_PATH",
            "BIGTINY_LITERT__TOKENIZER_PATH",
            "BIGTINY_LITERT__SUMMARIZER_MODEL_PATH",
        ] {
            assert!(env_of(&e, key).is_some(), "{key} should always be sent");
        }
    }

    /// An unset bm25 threshold must be *absent*, not empty: the daemon parses
    /// this one, and `""` would fail the parse and leave the default in place
    /// by accident rather than by design.
    #[test]
    fn an_unset_bm25_threshold_is_omitted_rather_than_blank() {
        let mut sn = snap();
        sn.memory.bm25_threshold = None;
        let e = daemon_env("", "", &sn, "");
        assert!(env_of(&e, "BIGTINY_MEMORY__BM25_THRESHOLD").is_none());

        sn.memory.bm25_threshold = Some(1.5);
        let e = daemon_env("", "", &sn, "");
        assert_eq!(
            env_of(&e, "BIGTINY_MEMORY__BM25_THRESHOLD").as_deref(),
            Some("1.5")
        );
    }

    /// The three bundled tool plugins get their directory base from this
    /// variable on Android and *only* on Android: their desktop cache path
    /// (`~/.cache/lean-goose-mcp`) is shared with existing user data, so
    /// overriding it there would orphan it.
    #[test]
    fn the_plugin_home_is_sent_only_where_it_is_needed() {
        let sn = snap();
        let e = daemon_env("", "", &sn, "");
        let sent = env_of(&e, "KITTY_PLUGIN_HOME");
        if cfg!(target_os = "android") {
            let dir = sent.expect("Android must be told where the plugins may write");
            assert!(
                !dir.trim().is_empty(),
                "an empty value is worse than none: the plugins would treat it as unset \
                 and fall back to the paths that don't work there"
            );
        } else {
            assert!(
                sent.is_none(),
                "desktop plugins resolve their own home; overriding it would move \
                 users' existing cache out from under them"
            );
        }
    }

    /// No duplicate keys. `Command::envs` would silently take the last, and
    /// `set_var` likewise — a duplicate would make the effective value depend
    /// on ordering nobody is looking at.
    #[test]
    fn no_key_is_emitted_twice() {
        let sn = snap();
        let e = daemon_env("", "", &sn, "");
        let mut keys: Vec<&str> = e.iter().map(|(k, _)| k.as_str()).collect();
        let before = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(before, keys.len(), "duplicate key in the daemon env");
    }
}
