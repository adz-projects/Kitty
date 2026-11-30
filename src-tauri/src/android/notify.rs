//! Post a one-shot system notification from Kotlin.
//!
//! `tauri-plugin-notification` is deliberately not registered on Android — its
//! `onNewIntent` handler force-closes the app under `launchMode="singleTask"`
//! (see `lib.rs`) — so notifications go through a small `@Command` on our own
//! `kitty-native` plugin instead. Each kind of notice has its own channel
//! (approvals loud, the rest quieter; the user tunes them in Android's
//! Settings), and a tap opens the chat it is about (#75): the Kotlin side
//! queues the tap for `android::intents::take`.
//!
//! Best-effort: a refused POST_NOTIFICATIONS permission or a failed round-trip
//! just means the user doesn't see a toast, which is a degradation and not an
//! error — every caller is already best-effort.

use serde::{Deserialize, Serialize};

use super::handle;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NotifyArgs<'a> {
    title: &'a str,
    body: &'a str,
    channel: &'a str,
    session_id: Option<&'a str>,
    action_id: Option<&'a str>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApprovalDecision {
    pub action_id: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub session_id: String,
    pub decision: String,
}

#[derive(Deserialize)]
struct PendingDecisionsReply {
    #[serde(default)]
    decisions: Vec<PendingApprovalDecision>,
}

/// Post `title`/`body` on `channel` (`approval`, `finished`, `failed`,
/// `degraded`). When `action_id` is `Some(..)` on `approval`, inline Allow/Deny
/// buttons are attached to the notification.
pub fn post(
    channel: &str,
    title: &str,
    body: &str,
    session_id: Option<&str>,
    action_id: Option<&str>,
) {
    let Ok(h) = handle() else { return };
    if let Err(e) = h.run_mobile_plugin::<serde_json::Value>(
        "postNotification",
        NotifyArgs {
            title,
            body,
            channel,
            session_id,
            action_id,
        },
    ) {
        tracing::debug!("could not post an Android notification: {e}");
    }
}

/// Collect any inline "Allow" / "Deny" actions tapped on approval notifications.
pub fn take_pending_approval_decisions() -> Result<Vec<PendingApprovalDecision>, String> {
    handle()?
        .run_mobile_plugin::<PendingDecisionsReply>("takePendingApprovalDecisions", ())
        .map(|r| r.decisions)
        .map_err(|e| format!("could not read approval notification actions: {e}"))
}
