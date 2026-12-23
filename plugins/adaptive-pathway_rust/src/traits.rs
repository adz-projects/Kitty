//! Trait that inverts the AP→daemon dependency. `adaptive_pathway` defines a
//! `StructuredChat` abstraction for "give me a JSON-schema-constrained chat
//! completion"; the daemon implements it over its `SummarizerChain` (local
//! llama.cpp first, then whatever chat provider is actually configured — see
//! `bigtiny_rust::agent::summarizer_chain`). This lets the engine depend on a
//! plain interface instead of a concrete daemon type, resolving the circular
//! dependency (orphan rule permits: foreign trait + local type inside
//! bigtiny_rust).

use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait StructuredChat: Send + Sync {
    /// Request a structured (JSON-schema-constrained) completion. Returns the
    /// parsed JSON content, or an error for the caller to treat as "this
    /// learn/consolidate pass is skipped" (never a hard failure).
    async fn structured_chat(
        &self,
        messages: Vec<Value>,
        schema: &Value,
    ) -> Result<Value, String>;
}

/// Whether an error from [`StructuredChat`] means the host stopped the call to
/// make way for something else (the user came back to the machine, a chat
/// needed the model's slot) rather than that it failed. The work is then left
/// as it was, to be picked up by a later pass, and the pass in hand ends.
pub fn is_yield(error: &str) -> bool {
    error.contains("yielded")
}

/// Chooses the chat a background pass about one session should use.
///
/// The idle sweep learns from many sessions, and each must be answered by its
/// own provider — on a shared engine, a single daemon-wide chat could be
/// another app's. The host implements this; anything that answers the same
/// for every session (tests, a single-provider host) gets it through the
/// `Arc` impl below.
#[async_trait]
pub trait SessionChat: Send + Sync {
    type Chat: StructuredChat;
    async fn for_session(&self, session_id: &str) -> Self::Chat;
    /// The chat for a pass about no one session (cross-session synthesis).
    /// A host must route it to the app's own provider, never a cross-app
    /// default; the default suits hosts with one provider for everything.
    async fn for_background(&self) -> Self::Chat {
        self.for_session("").await
    }
}

#[async_trait]
impl<S: StructuredChat + ?Sized> StructuredChat for std::sync::Arc<S> {
    async fn structured_chat(
        &self,
        messages: Vec<Value>,
        schema: &Value,
    ) -> Result<Value, String> {
        self.as_ref().structured_chat(messages, schema).await
    }
}

#[async_trait]
impl<S: StructuredChat + ?Sized> SessionChat for std::sync::Arc<S> {
    type Chat = std::sync::Arc<S>;
    async fn for_session(&self, _session_id: &str) -> Self::Chat {
        self.clone()
    }
}

/// A mock `StructuredChat` for tests that returns a canned response.
pub struct MockChat {
    pub response: Value,
}

#[async_trait]
impl StructuredChat for MockChat {
    async fn structured_chat(
        &self,
        _messages: Vec<Value>,
        _schema: &Value,
    ) -> Result<Value, String> {
        Ok(self.response.clone())
    }
}

/// An optional judge the host can hand the engine -- BigTiny wires its
/// per-app decision model here (`bigtiny2_daemon::decider`). Both questions
/// are optimisations: `None` means "no opinion", and the engine then does
/// exactly what it would have done without a gate.
#[async_trait]
pub trait MemoryGate: Send + Sync {
    /// `Some(p)` when a learn pass over `chunk` should be skipped, with `p`
    /// the judged probability that it holds anything durable about the user
    /// (recorded in the audit log). `None` = learn as usual.
    async fn skip_learning(&self, chunk: &str) -> Option<f32>;

    /// How relevant each belief is to `message`, by position (`None` for a
    /// belief it gave no answer for), and the probability below which a
    /// belief should not be injected at all.
    async fn belief_relevance(
        &self,
        message: &str,
        beliefs: &[&str],
    ) -> Option<(Vec<Option<f32>>, f32)>;
}

/// A scripted `MemoryGate` for tests.
pub struct MockGate {
    /// Returned by `skip_learning`.
    pub skip: Option<f32>,
    /// Relevance by substring: a belief containing the key gets the value.
    pub relevance: Vec<(String, f32)>,
    pub drop_below: f32,
}

#[async_trait]
impl MemoryGate for MockGate {
    async fn skip_learning(&self, _chunk: &str) -> Option<f32> {
        self.skip
    }

    async fn belief_relevance(
        &self,
        _message: &str,
        beliefs: &[&str],
    ) -> Option<(Vec<Option<f32>>, f32)> {
        if self.relevance.is_empty() {
            return None;
        }
        let ps = beliefs
            .iter()
            .map(|b| {
                self.relevance
                    .iter()
                    .find(|(k, _)| b.contains(k.as_str()))
                    .map(|(_, p)| *p)
            })
            .collect();
        Some((ps, self.drop_below))
    }
}

/// When the background sweep may run learn passes (the host's overnight
/// window, on desktop). Consolidation and maintenance are cheap and run
/// regardless.
#[async_trait]
pub trait LearnSchedule: Send + Sync {
    /// How many sessions this tick may learn, or `None` for "not now".
    async fn learn_batch(&self) -> Option<usize>;
    /// Called just before each learn pass, so the host can keep the machine
    /// awake while there is work.
    fn working(&self) {}
}

/// Learn whenever there is work, a few sessions per tick: the default.
pub struct AlwaysLearn;

#[async_trait]
impl LearnSchedule for AlwaysLearn {
    async fn learn_batch(&self) -> Option<usize> {
        Some(crate::background::IDLE_SWEEP_BATCH)
    }
}
