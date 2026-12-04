//! On-demand connectivity+auth probe for a provider profile.

use std::time::Duration;

use super::endpoint;
use super::keyring::get_secret_async;
use super::ProviderProfile;

/// One timeout for every probe here. Long enough for a cold remote endpoint,
/// short enough that "Retry connection check" doesn't feel hung.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// `GET /api/version` — treat any successful HTTP response as "up".
///
/// Lives here rather than in a shared Ollama module because this is now the
/// *only* Ollama probe Kitty performs: the app no longer manages an Ollama
/// process, it just lets you point a provider profile at one you run yourself.
async fn probe_version(client: &reqwest::Client, base_url: &str) -> bool {
    let url = format!("{}/api/version", base_url.trim_end_matches('/'));
    client.get(url).timeout(PROBE_TIMEOUT).send().await.is_ok()
}

/// `GET /api/tags` — true if the exact `tag` is installed on that server.
async fn has_model_tag(client: &reqwest::Client, base_url: &str, tag: &str) -> bool {
    let url = format!("{}/api/tags", base_url.trim_end_matches('/'));
    match client.get(url).timeout(PROBE_TIMEOUT).send().await {
        Ok(resp) => match resp.json::<serde_json::Value>().await {
            Ok(json) => tags_response_has_tag(&json, tag),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// Pure matching logic behind `has_model_tag`, split out so it's unit
/// testable without standing up a live (or mocked) Ollama server.
fn tags_response_has_tag(json: &serde_json::Value, tag: &str) -> bool {
    json.get("models")
        .and_then(|m| m.as_array())
        .map(|a| {
            a.iter()
                .any(|m| m.get("name").and_then(|n| n.as_str()) == Some(tag))
        })
        .unwrap_or(false)
}

/// Lightweight, on-demand connectivity+auth probe for a provider profile —
/// never used for a background poll (that was deliberately removed, see
/// `emit_health_from_send_result`'s doc comment); only called from
/// `activate_provider` (reject a switch to a non-functioning provider) and
/// the manual "Retry connection check" command. `Ok(())` means the profile
/// looks usable; `Err(String)` is a human-readable reason to show the user.
pub async fn test_connection(profile: &ProviderProfile) -> Result<(), String> {
    let key = get_secret_async(profile.secret_account()).await;
    test_connection_with_key(profile, key).await
}

/// [`test_connection`] with the key given rather than read from the store —
/// for a card still being edited, whose key may not be saved yet.
pub async fn test_connection_with_key(
    profile: &ProviderProfile,
    key: Option<String>,
) -> Result<(), String> {
    if !profile.is_usable() && profile.provider_type != "local" {
        return Err("this provider is disabled".into());
    }
    match profile.provider_type.as_str() {
        // Retired: there is no local chat engine (decision #65).
        "local" => Err(
            "the \"On this device\" provider type is no longer supported — choose another provider"
                .into(),
        ),
        "ollama" => {
            let client = crate::util::http_client();
            if !probe_version(&client, &profile.base_url).await {
                return Err(format!("couldn't reach Ollama at {}", profile.base_url));
            }
            // A card's model, or every checked model of a provider.
            let models: Vec<&String> = if profile.provider_id.is_some() {
                profile.models.iter().collect()
            } else {
                profile.checked_models().collect()
            };
            for model in models {
                if !has_model_tag(&client, &profile.base_url, model).await {
                    return Err(format!(
                        "Ollama is reachable, but \"{model}\" isn't installed"
                    ));
                }
            }
            Ok(())
        }
        "openrouter" => {
            let key = key
                .clone()
                .ok_or("no API key for this provider — add one")?;
            crate::openrouter::get_credits(&key).await.map(|_| ())
        }
        "anthropic" => {
            let key = key
                .clone()
                .ok_or("no API key for this provider — add one")?;
            let client = crate::util::http_client();
            let url = format!("{}/v1/models", profile.base_url.trim_end_matches('/'));
            let resp = client
                .get(url)
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|e| format!("could not reach Anthropic: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Anthropic returned {} — check the API key",
                    resp.status()
                ));
            }
            Ok(())
        }
        // Fireworks/DeepInfra are plain OpenAI-compatible hosted endpoints —
        // same `/models` probe as openai/custom_openai, no dialect-specific
        // handling needed (see bigtiny/providers.rs's
        // `bigtiny_provider_target`, which already maps both to the
        // `openai_compat` wire dialect via its catch-all else-branch).
        "openai" | "custom_openai" | "fireworks" | "deepinfra" => {
            let client = crate::util::http_client();
            // A schemeless entry fans out to https-then-http, so a LAN box
            // typed as `host:port` works without the user knowing which one
            // it speaks. See `endpoint::candidates`.
            let urls = endpoint::candidates(&profile.base_url);
            let mut attempts: Vec<(String, String)> = Vec::new();
            for base in urls {
                let url = format!("{base}/models");
                let mut req = client.get(url).timeout(Duration::from_secs(10));
                if let Some(key) = key.clone() {
                    req = req.bearer_auth(key);
                }
                match req.send().await {
                    // A custom endpoint typed without `/v1` (e.g. Ollama or
                    // llama-server root) answers 404 on `/models` — retry
                    // `/v1/models` automatically before reporting failure.
                    Ok(resp)
                        if resp.status() == reqwest::StatusCode::NOT_FOUND
                            && profile.provider_type == "custom_openai" =>
                    {
                        if let Some(v1_base) = endpoint::with_v1_fallback(&base) {
                            let mut v1_req = client
                                .get(format!("{v1_base}/models"))
                                .timeout(Duration::from_secs(10));
                            if let Some(key) = key.clone() {
                                v1_req = v1_req.bearer_auth(key);
                            }
                            if let Ok(v1_resp) = v1_req.send().await {
                                if v1_resp.status().is_success() {
                                    return Ok(());
                                }
                                return Err(format!("{v1_base} returned {}", v1_resp.status()));
                            }
                        }
                        return Err(format!("{base} returned {}", resp.status()));
                    }
                    // A reachable endpoint that rejects us is a *different*
                    // problem from an unreachable one, and trying the other
                    // scheme won't fix a bad key — report it and stop.
                    Ok(resp) if !resp.status().is_success() => {
                        return Err(format!("{base} returned {}", resp.status()));
                    }
                    Ok(_) => return Ok(()),
                    Err(e) => attempts.push((base, endpoint::humanize(&e))),
                }
            }
            Err(endpoint::unreachable_message(&attempts))
        }
        other => Err(format!("unknown provider type: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    trait Upgraded {
        fn upgraded(self) -> Self;
    }
    impl Upgraded for ProviderProfile {
        fn upgraded(mut self) -> Self {
            crate::config::providers::upgrade_to_model_lists(std::slice::from_mut(&mut self));
            self
        }
    }

    /// Deliberately omits `id`/`name`/`provider_type`/`base_url`/`models` —
    /// callers fill those in per test. Every other field is a plausible
    /// unconfigured default (`ProviderProfile` has no `Default` impl).
    fn profile(
        id: &str,
        provider_type: &str,
        base_url: &str,
        models: Vec<&str>,
    ) -> ProviderProfile {
        ProviderProfile {
            id: id.to_string(),
            name: "test".to_string(),
            provider_type: provider_type.to_string(),
            base_url: base_url.to_string(),
            models: models.into_iter().map(String::from).collect(),
            is_trusted: false,
            subagent_role: None,
            temperature: None,
            top_p: None,
            top_k: None,
            min_p: None,
            presence_penalty: None,
            frequency_penalty: None,
            max_tokens: None,
            context_length: None,
            supports_vision: false,
            system_prompt: None,
            prompt_idle_timeout_secs: None,
            parallel_slots: None,
            supports_tools: None,
            disabled_reason: None,
            created_at: String::new(),
            ..Default::default()
        }
        .upgraded()
    }

    /// A fresh, never-`set_secret`-called profile id — `get_secret_async`
    /// reads Windows Credential Manager for real (there's no injectable
    /// fake), but a lookup for an id that was never stored is a fast, local,
    /// deterministic "not found", not a flaky/networked call, so this is
    /// safe to rely on directly rather than needing a mock (unlike
    /// `keyring.rs`'s own tests, which specifically exercise error
    /// classification paths that real Credential Manager calls can't
    /// reliably reproduce on demand).
    fn unconfigured_id() -> String {
        format!("test-connection-unused-{}", uuid_like())
    }

    fn uuid_like() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        format!(
            "{}-{:?}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            std::thread::current().id()
        )
    }

    #[tokio::test]
    async fn unknown_provider_type_is_rejected_without_any_network_call() {
        let p = profile("p1", "not-a-real-provider", "http://127.0.0.1:1", vec![]);
        let result = test_connection(&p).await;
        assert_eq!(
            result,
            Err("unknown provider type: not-a-real-provider".to_string())
        );
    }

    #[tokio::test]
    async fn ollama_unreachable_server_is_a_clear_error() {
        // Nothing is listening on this port — the connection itself fails,
        // distinct from a server that responds with an error status.
        let p = profile("p1", "ollama", "http://127.0.0.1:1", vec![]);
        let result = test_connection(&p).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("couldn't reach Ollama"));
    }

    #[tokio::test]
    async fn ollama_reachable_but_model_not_installed() {
        let mut server = mockito::Server::new_async().await;
        let _version = server
            .mock("GET", "/api/version")
            .with_status(200)
            .create_async()
            .await;
        let _tags = server
            .mock("GET", "/api/tags")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"models": [{"name": "other-model"}]}"#)
            .create_async()
            .await;

        let p = profile("p1", "ollama", &server.url(), vec!["missing-model"]);
        let result = test_connection(&p).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("isn't installed"));
    }

    #[tokio::test]
    async fn ollama_reachable_and_model_installed_is_ok() {
        let mut server = mockito::Server::new_async().await;
        let _version = server
            .mock("GET", "/api/version")
            .with_status(200)
            .create_async()
            .await;
        let _tags = server
            .mock("GET", "/api/tags")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"models": [{"name": "llama3"}]}"#)
            .create_async()
            .await;

        let p = profile("p1", "ollama", &server.url(), vec!["llama3"]);
        let result = test_connection(&p).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn ollama_reachable_with_no_model_configured_only_checks_reachability() {
        let mut server = mockito::Server::new_async().await;
        let _version = server
            .mock("GET", "/api/version")
            .with_status(200)
            .create_async()
            .await;

        let p = profile("p1", "ollama", &server.url(), vec![]);
        let result = test_connection(&p).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn custom_openai_reachable_with_no_key_stored_is_ok() {
        let mut server = mockito::Server::new_async().await;
        let _models = server
            .mock("GET", "/models")
            .with_status(200)
            .create_async()
            .await;

        let p = profile(&unconfigured_id(), "custom_openai", &server.url(), vec![]);
        let result = test_connection(&p).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn fireworks_reachable_with_no_key_stored_is_ok() {
        // Same shape as `custom_openai_reachable_with_no_key_stored_is_ok` —
        // Fireworks/DeepInfra both fell through to the `other => Err(...)`
        // catch-all before this dialect was added to the shared
        // `"openai" | "custom_openai" | ...` arm; this is the regression
        // guard for that.
        let mut server = mockito::Server::new_async().await;
        let _models = server
            .mock("GET", "/models")
            .with_status(200)
            .create_async()
            .await;

        let p = profile(&unconfigured_id(), "fireworks", &server.url(), vec![]);
        let result = test_connection(&p).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn deepinfra_reachable_with_no_key_stored_is_ok() {
        let mut server = mockito::Server::new_async().await;
        let _models = server
            .mock("GET", "/models")
            .with_status(200)
            .create_async()
            .await;

        let p = profile(&unconfigured_id(), "deepinfra", &server.url(), vec![]);
        let result = test_connection(&p).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn custom_openai_without_v1_falls_back_to_v1_models_on_404() {
        let mut server = mockito::Server::new_async().await;
        let _root = server
            .mock("GET", "/models")
            .with_status(404)
            .create_async()
            .await;
        let _v1 = server
            .mock("GET", "/v1/models")
            .with_status(200)
            .create_async()
            .await;

        let p = profile(&unconfigured_id(), "custom_openai", &server.url(), vec![]);
        let result = test_connection(&p).await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn custom_openai_non_success_status_is_a_clear_error() {
        let mut server = mockito::Server::new_async().await;
        let _models = server
            .mock("GET", "/models")
            .with_status(401)
            .create_async()
            .await;

        let p = profile(&unconfigured_id(), "custom_openai", &server.url(), vec![]);
        let result = test_connection(&p).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("401"));
    }

    #[tokio::test]
    async fn openrouter_without_a_stored_key_is_rejected_before_any_network_call() {
        let p = profile(
            &unconfigured_id(),
            "openrouter",
            "http://127.0.0.1:1",
            vec![],
        );
        let result = test_connection(&p).await;
        assert_eq!(
            result,
            Err("no API key for this provider — add one".to_string())
        );
    }

    #[tokio::test]
    async fn anthropic_without_a_stored_key_is_rejected_before_any_network_call() {
        let p = profile(
            &unconfigured_id(),
            "anthropic",
            "http://127.0.0.1:1",
            vec![],
        );
        let result = test_connection(&p).await;
        assert_eq!(
            result,
            Err("no API key for this provider — add one".to_string())
        );
    }

    /// The tag match is exact, not a prefix: `qwen3-embedding:0.6b` and
    /// `:4b` are different models in different latent spaces, and treating
    /// one as the other would silently mix them. Moved here from
    /// `lifecycle/ollama_proc.rs` when managed Ollama was retired — the logic
    /// still guards the one Ollama probe Kitty kept.
    #[test]
    fn tags_response_has_tag_matches_exact_name() {
        let body = serde_json::json!({
            "models": [
                {"name": "llama3.2:3b"},
                {"name": "qwen3-embedding:0.6b"},
            ]
        });
        assert!(tags_response_has_tag(&body, "qwen3-embedding:0.6b"));
    }

    #[test]
    fn tags_response_has_tag_rejects_different_size_tag() {
        let body = serde_json::json!({ "models": [{"name": "qwen3-embedding:4b"}] });
        assert!(!tags_response_has_tag(&body, "qwen3-embedding:0.6b"));
    }

    #[test]
    fn tags_response_has_tag_false_when_absent() {
        let body = serde_json::json!({ "models": [{"name": "llama3.2:3b"}] });
        assert!(!tags_response_has_tag(&body, "qwen3-embedding:0.6b"));
    }

    #[test]
    fn tags_response_has_tag_false_on_empty_models() {
        let body = serde_json::json!({ "models": [] });
        assert!(!tags_response_has_tag(&body, "qwen3-embedding:0.6b"));
    }

    /// A server that answers with something other than Ollama's shape must
    /// read as "tag absent", not panic.
    #[test]
    fn tags_response_has_tag_false_on_malformed_response() {
        let body = serde_json::json!({ "unexpected": "shape" });
        assert!(!tags_response_has_tag(&body, "qwen3-embedding:0.6b"));
    }
}
