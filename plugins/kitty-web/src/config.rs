//! What a host tells this server: where its own storage goes and which
//! search credentials it holds.
//!
//! A stdio binary gets these from its environment, which its host sets per
//! child at spawn. A host that links this crate in-process (the daemon on
//! Android) has no per-server environment to hand over: every server it runs
//! shares one process. It used to fall back on that process's environment,
//! which is how turning Brave off in Settings left `BRAVE_API_KEY` in place
//! and Brave still in use until the app was relaunched.
//! [`crate::serve_in_process`] now takes this struct explicitly, and the stdio
//! `main` builds the same struct from its environment, so both hosting modes
//! run one code path.
//!
//! The handler runs each tool call inside [`scope`] (a task-local), and
//! [`spawn_blocking`] carries the scoped value onto the blocking pool;
//! [`current`] reads whichever is in effect. Code running outside any server
//! (unit tests, a library caller) sees the process environment, read fresh.
//!
//! Duplicated from `kitty-tools`' `config.rs` rather than shared, for the
//! reason `paths.rs` gives.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use crate::paths::PLUGIN_HOME_ENV;

/// The variable holding a Brave Search API key. Unset or empty means no
/// Brave: the key-free engines only (`search.rs`).
pub const BRAVE_API_KEY_ENV: &str = "BRAVE_API_KEY";
/// The variable holding a Firecrawl API key. Unset or empty means Firecrawl's
/// key-free search, capped per address per day (`firecrawl.rs`).
pub const FIRECRAWL_API_KEY_ENV: &str = "FIRECRAWL_API_KEY";
/// The user's contact details (an email address or a web address), sent to
/// Wikipedia in the user agent so its higher rate limit applies
/// (`wikipedia.rs`). Unset or empty sends none.
pub const CONTACT_ENV: &str = "KITTY_WEB_CONTACT";

/// The decision model's endpoint; unset or empty means none (`decider.rs`).
pub const DECIDER_URL_ENV: &str = "KITTY_DECIDER_URL";
/// Its wire dialect (`systemone`).
pub const DECIDER_DIALECT_ENV: &str = "KITTY_DECIDER_DIALECT";
/// The web checks switched on, comma-separated (`page_classify`,
/// `search_rerank`).
pub const DECIDER_FEATURES_ENV: &str = "KITTY_DECIDER_FEATURES";
/// Threshold overrides as a JSON object (`page_classify_min`).
pub const DECIDER_THRESHOLDS_ENV: &str = "KITTY_DECIDER_THRESHOLDS";
/// Bearer token for a hosted endpoint (`systemone-url`); unset for none.
pub const DECIDER_API_KEY_ENV: &str = "KITTY_DECIDER_API_KEY";
/// Model id sent in the body to a hosted endpoint; unset for none.
pub const DECIDER_MODEL_ENV: &str = "KITTY_DECIDER_MODEL";

/// Everything this server reads from its host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InProcessConfig {
    /// The chat this call files its downloads, saved searches and scratchpad
    /// under, when the engine named one ([`take_chat`]). Set per call, never
    /// from the environment.
    pub chat: Option<String>,
    /// This call's session can open a saved page with `doc_open` and
    /// `doc_read` ([`take_docs`]). Set per call, never from the environment.
    pub docs: bool,
    /// This server's storage root (the download cache, search offloads).
    pub plugin_home: Option<PathBuf>,
    /// A Brave Search API key; empty when Brave is not configured.
    pub brave_api_key: String,
    /// A Firecrawl API key; empty for Firecrawl's key-free search.
    pub firecrawl_api_key: String,
    /// Contact details for Wikipedia's user agent; empty for none.
    pub contact: String,
    /// The decision model's endpoint; empty when there is none.
    pub decider_url: String,
    pub decider_dialect: String,
    pub decider_features: Vec<String>,
    /// Raw JSON object of threshold overrides; empty for none.
    pub decider_thresholds: String,
    /// Bearer token for a hosted endpoint; empty for none.
    pub decider_api_key: String,
    /// Model id for a hosted endpoint; empty for none.
    pub decider_model: String,
    /// Additional session-granted directories (`KITTY_ALLOWED_DIRS`).
    pub allowed_dirs: Vec<PathBuf>,
    /// File containing JSON array of session-granted directories (`KITTY_ALLOWED_DIRS_FILE`).
    pub allowed_dirs_file: Option<PathBuf>,
}

/// The hidden argument the engine names a call's chat with (the engine's
/// `agent::sandbox::CHAT_ARG`). Each chat's files live in
/// `<plugin home>/.cache/kitty-chats/<chat>/` ([`InProcessConfig::chat_dir`]),
/// so one chat cannot list, read or delete another's.
pub const CHAT_ARG: &str = "_kitty_chat";

/// Remove the chat argument from a call's arguments, returning it when it is
/// a plain folder name: 1 to 64 ASCII letters, digits, `-` or `_` (the
/// alphabet the engine sends). Anything else is dropped.
pub fn take_chat(
    arguments: &mut Option<serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let raw = arguments.as_mut()?.remove(CHAT_ARG)?;
    let s = raw.as_str()?;
    let ok = !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then(|| s.to_string())
}

/// The hidden argument the engine sets when the session offers `doc_open` and
/// `doc_read` (the engine's `agent::sandbox::DOCS_ARG`): a page too long for
/// the reply is then saved whole as well. Without it a scrape's reply is the
/// one every other session gets.
pub const DOCS_ARG: &str = "_kitty_docs";

/// Remove the docs argument from a call's arguments, returning its value.
pub fn take_docs(arguments: &mut Option<serde_json::Map<String, serde_json::Value>>) -> bool {
    arguments.as_mut().and_then(|a| a.remove(DOCS_ARG)) == Some(serde_json::Value::Bool(true))
}

impl InProcessConfig {
    /// This call's chat folder, when the engine named a chat.
    pub fn chat_dir(&self) -> Option<PathBuf> {
        Some(
            self.plugin_home
                .as_ref()?
                .join(".cache")
                .join("kitty-chats")
                .join(self.chat.as_ref()?),
        )
    }

    /// This configuration for a call the engine filed under `chat`.
    pub fn for_chat(self: &Arc<Self>, chat: Option<String>) -> Arc<Self> {
        match chat {
            Some(chat) => Arc::new(Self {
                chat: Some(chat),
                ..(**self).clone()
            }),
            None => Arc::clone(self),
        }
    }

    /// This configuration for a call whose session can (or cannot) open a
    /// saved page.
    pub fn with_docs(self: Arc<Self>, docs: bool) -> Arc<Self> {
        if docs == self.docs {
            return self;
        }
        Arc::new(Self {
            docs,
            ..(*self).clone()
        })
    }
}

impl InProcessConfig {
    /// Build from a key lookup, using the same variable names the stdio
    /// binary reads from its environment.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let non_empty = |key: &str| get(key).filter(|v| !v.trim().is_empty());
        let plugin_home = [PLUGIN_HOME_ENV, "USERPROFILE", "HOME"]
            .into_iter()
            .find_map(|key| non_empty(key).map(PathBuf::from))
            .or_else(dirs::home_dir);
        Self {
            chat: None,
            docs: false,
            plugin_home,
            brave_api_key: non_empty(BRAVE_API_KEY_ENV).unwrap_or_default(),
            firecrawl_api_key: non_empty(FIRECRAWL_API_KEY_ENV).unwrap_or_default(),
            contact: non_empty(CONTACT_ENV)
                .map(|c| c.trim().to_string())
                .unwrap_or_default(),
            decider_url: non_empty(DECIDER_URL_ENV).unwrap_or_default(),
            decider_dialect: non_empty(DECIDER_DIALECT_ENV).unwrap_or_default(),
            decider_features: non_empty(DECIDER_FEATURES_ENV)
                .map(|v| {
                    v.split(',')
                        .map(|f| f.trim().to_string())
                        .filter(|f| !f.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            decider_thresholds: non_empty(DECIDER_THRESHOLDS_ENV).unwrap_or_default(),
            decider_api_key: non_empty(DECIDER_API_KEY_ENV).unwrap_or_default(),
            decider_model: non_empty(DECIDER_MODEL_ENV).unwrap_or_default(),
            allowed_dirs: non_empty("KITTY_ALLOWED_DIRS")
                .map(|v| {
                    std::env::split_paths(&v)
                        .filter(|p| !p.as_os_str().is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            allowed_dirs_file: non_empty("KITTY_ALLOWED_DIRS_FILE").map(PathBuf::from),
        }
    }

    /// Build from this process's environment - the stdio binary's source.
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Build from an explicit map of the same variables - an in-process
    /// host's source. Nothing is read from the process environment except
    /// the OS home-directory fallback, so a key the host removed is gone.
    pub fn from_map(map: &HashMap<String, String>) -> Self {
        Self::from_lookup(|key| map.get(key).cloned())
    }
}

tokio::task_local! {
    static SCOPED: Arc<InProcessConfig>;
}

thread_local! {
    static ON_BLOCKING_THREAD: RefCell<Option<Arc<InProcessConfig>>> = const { RefCell::new(None) };
}

/// The configuration in effect for the code running now.
pub fn current() -> Arc<InProcessConfig> {
    if let Ok(config) = SCOPED.try_with(Arc::clone) {
        return config;
    }
    if let Some(config) = ON_BLOCKING_THREAD.with(|slot| slot.borrow().clone()) {
        return config;
    }
    Arc::new(InProcessConfig::from_env())
}

/// Run `fut` with `config` in effect.
pub async fn scope<F: Future>(config: Arc<InProcessConfig>, fut: F) -> F::Output {
    SCOPED.scope(config, fut).await
}

/// `tokio::task::spawn_blocking`, carrying the configuration in effect onto
/// the blocking thread.
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let config = current();
    tokio::task::spawn_blocking(move || {
        /// Restores the thread's previous value even if `f` panics - pool
        /// threads are reused, and a leftover would leak into the next call.
        struct Restore(Option<Arc<InProcessConfig>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = self.0.take();
                ON_BLOCKING_THREAD.with(|slot| *slot.borrow_mut() = previous);
            }
        }
        let _restore = Restore(ON_BLOCKING_THREAD.with(|slot| slot.replace(Some(config))));
        f()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chat_argument_is_taken_out_and_checked() {
        let mut args = Some(
            serde_json::json!({"url": "u", "_kitty_chat": "chat-1"})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(take_chat(&mut args).as_deref(), Some("chat-1"));
        assert!(!args.as_ref().unwrap().contains_key(CHAT_ARG), "removed");
        let mut args = serde_json::json!({"url": "u", "_kitty_docs": true})
            .as_object()
            .cloned();
        assert!(take_docs(&mut args));
        assert!(!args.as_ref().unwrap().contains_key(DOCS_ARG), "removed");
        assert!(!take_docs(&mut args));
        for bad in ["../x", "a/b", "", "C:\\x"] {
            let mut args = Some(
                serde_json::json!({ "_kitty_chat": bad })
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            assert_eq!(take_chat(&mut args), None, "{bad:?}");
            assert!(args.unwrap().is_empty(), "dropped either way");
        }
        let config = Arc::new(InProcessConfig {
            plugin_home: Some(PathBuf::from("/home")),
            ..Default::default()
        });
        assert_eq!(config.chat_dir(), None);
        assert_eq!(
            config.for_chat(Some("c1".into())).chat_dir(),
            Some(
                PathBuf::from("/home")
                    .join(".cache")
                    .join("kitty-chats")
                    .join("c1")
            )
        );
    }

    #[test]
    fn a_map_round_trips_every_field() {
        let map: HashMap<String, String> = [
            (PLUGIN_HOME_ENV.to_string(), "home".to_string()),
            (BRAVE_API_KEY_ENV.to_string(), "k".to_string()),
            (FIRECRAWL_API_KEY_ENV.to_string(), "fc-k".to_string()),
            (CONTACT_ENV.to_string(), " me@example.org ".to_string()),
            (DECIDER_URL_ENV.to_string(), "http://box:8080".to_string()),
            (DECIDER_DIALECT_ENV.to_string(), "systemone".to_string()),
            (
                DECIDER_FEATURES_ENV.to_string(),
                "page_classify, search_rerank".to_string(),
            ),
            (
                DECIDER_THRESHOLDS_ENV.to_string(),
                "{\"page_classify_min\":0.8}".to_string(),
            ),
        ]
        .into();
        assert_eq!(
            InProcessConfig::from_map(&map),
            InProcessConfig {
                plugin_home: Some(PathBuf::from("home")),
                brave_api_key: "k".to_string(),
                firecrawl_api_key: "fc-k".to_string(),
                contact: "me@example.org".to_string(),
                decider_url: "http://box:8080".to_string(),
                decider_dialect: "systemone".to_string(),
                decider_features: vec!["page_classify".to_string(), "search_rerank".to_string()],
                decider_thresholds: "{\"page_classify_min\":0.8}".to_string(),
                ..Default::default()
            }
        );
    }

    /// A key the host dropped from the map is gone, whatever the process
    /// environment holds - the Brave toggle bug.
    #[test]
    fn a_missing_key_means_no_brave() {
        assert!(InProcessConfig::from_map(&HashMap::new())
            .brave_api_key
            .is_empty());
    }

    #[tokio::test]
    async fn the_scoped_value_reaches_blocking_threads() {
        let config = Arc::new(InProcessConfig {
            brave_api_key: "scoped".to_string(),
            ..Default::default()
        });
        let seen = scope(config, async {
            (
                current().brave_api_key.clone(),
                spawn_blocking(|| current().brave_api_key.clone())
                    .await
                    .unwrap(),
            )
        })
        .await;
        assert_eq!(seen, ("scoped".to_string(), "scoped".to_string()));
    }
}
