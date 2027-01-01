use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::Utc;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::config::HITLConfig;
use crate::storage::hitl_rules;

/// Maximum age of a pending approval before it's swept stale.
const MAX_PENDING_AGE: Duration = Duration::from_secs(3600);

/// Tools whose every call goes to a person, whatever the rules, patterns, app
/// policy or a delegate's `tool_allow` say: the call *is* a question for the
/// user. `propose_tidy` asks them to approve a list of chats to delete
/// (`crate::tidy`); `propose_schedule` a scheduled task
/// (`crate::schedule_draft`); `/ssh`'s three tools (`crate::ssh_draft`), which
/// the client answers only after it has run what they ask for.
pub const ALWAYS_ASK_TOOLS: &[&str] = &[
    "propose_tidy",
    "propose_schedule",
    "propose_schedule_change",
    "ssh_inspect",
    "propose_ssh_plan",
    "run_ssh_script",
];

/// How long an always-ask call waits for its answer. Longer than an ordinary
/// approval: it is a deliberate checkpoint, not an interruption, and a plan
/// left for the evening should still be there in the morning.
pub const ALWAYS_ASK_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

/// Longest user message passed on with a decision.
const MAX_MESSAGE_CHARS: usize = 4000;

/// Whether every call to `tool_name` must be put to the user.
pub fn is_always_ask(tool_name: &str, config: &HITLConfig) -> bool {
    ALWAYS_ASK_TOOLS.contains(&tool_name) || config.always_ask_tools.iter().any(|t| t == tool_name)
}

/// Compiled-regex cache for HITL rule `args_pattern`s. `match_rule` runs once
/// per tool call, so compiling a pattern from scratch on every invocation (the
/// old code) turned a tiny string compare into a full regex parse each time.
/// `Regex::new` is cheap-but-not-free and callers only ever insert valid or
/// gracefully-invalid patterns, so a small unbounded cache is fine. The mutex
/// is held only for the map lookup/insert, never across any await.
static REGEX_CACHE: Lazy<Mutex<HashMap<String, Option<regex::Regex>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Ceiling on `REGEX_CACHE`. See `compiled_regex`.
const REGEX_CACHE_MAX: usize = 256;

/// A pending tool call awaiting human approval.
#[derive(Debug, Clone)]
pub struct PendingAction {
    pub action_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub tool_args: Value,
    /// Monotonic clock, used only for the stale-sweep age check.
    pub created_at: Instant,
    /// Wall-clock timestamp, used for the serialized `created_at` field —
    /// `Instant` has no fixed epoch, so what used to go out over the wire
    /// was "seconds since this action was created", not a real date. The
    /// UI (`GET /api/chat/{id}/pending`) renders that as a garbage date.
    pub created_at_utc: chrono::DateTime<Utc>,
    /// How long this action may wait before the sweep drops it: the waiter's
    /// own timeout, so a long checkpoint is not swept out from under it.
    pub max_age: Duration,
    /// True when the engine forced this approval for a concrete safety,
    /// containment, or scope reason (no client may auto-approve it).
    pub escalated: bool,
    /// Why this approval was requested.
    pub reason: Option<String>,
    /// The capability the chat's provider must ask for (`agent::access`), as
    /// on the `HitlPause` event.
    pub access: Option<String>,
    /// Whose saved answers this one joins if it is "always allow"
    /// (`AccessPolicy::scope`). `None`: every provider's.
    pub scope: Option<String>,
    /// The names an "always allow" is saved under, when not the tool's: one
    /// Google search can cover several accounts (`crate::google::tools`).
    pub rules: Vec<String>,
    /// What to show instead of the arguments, as on the `HitlPause` event.
    pub card: Option<Value>,
}

impl PendingAction {
    pub fn to_dict(&self) -> Value {
        json!({
            "action_id": self.action_id,
            "session_id": self.session_id,
            "tool_name": self.tool_name,
            "tool_args": self.tool_args,
            "created_at": self.created_at_utc.to_rfc3339(),
            "escalated": self.escalated,
            "reason": self.reason,
            "access": self.access,
            "card": self.card,
        })
    }
}

/// Decision returned by HITL checks.
#[derive(Debug, Clone)]
pub struct HITLDecision {
    pub action: String,
    pub reason: Option<String>,
    pub pending_action_id: Option<String>,
    /// True only when no auto-reject pattern, always-allow pattern or stored
    /// rule matched and this decision came from `config.hitl.default_policy`.
    ///
    /// It is the difference between "the user decided this needs a human" and
    /// "nobody has decided anything about this tool yet", which a bare
    /// `needs_approval` cannot express. An unattended run (a specialist) needs
    /// that distinction: its `tool_allow` list is a decision the user already
    /// made in advance, so it may proceed past the *undecided* case, but must
    /// still honour an explicit rule, a containment escalation, or a rule this
    /// code could not parse. See `agent::loop_`'s `hitl_auto_reject` branch.
    pub from_default_policy: bool,
}

impl HITLDecision {
    pub fn to_dict(&self) -> Value {
        json!({
            "action": self.action,
            "reason": self.reason,
            "pending_action_id": self.pending_action_id,
        })
    }
}

/// HITL (Human-In-The-Loop) manager: controls tool call approvals.
pub struct HITLManager {
    pool: SqlitePool,
    pub config: HITLConfig,
    pending: HashMap<String, PendingAction>,
    session_pending: HashMap<String, Vec<String>>,
    /// A recorded answer: the decision, the user's message, when.
    decisions: HashMap<String, (String, Option<String>, Instant)>,
}

impl HITLManager {
    pub fn new(pool: SqlitePool, config: HITLConfig) -> Self {
        Self {
            pool,
            config,
            pending: HashMap::new(),
            session_pending: HashMap::new(),
            decisions: HashMap::new(),
        }
    }

    /// Remove stale pending actions and decisions.
    fn sweep_stale(&mut self) {
        // Per-entry `elapsed()` compare, not `Instant::now() - MAX_PENDING_AGE`:
        // `Instant` is boot-relative, so the subtraction panics outright on a
        // host with uptime < 1h (and `checked_sub(..).unwrap_or_else(Instant::now)`
        // would instead sweep *every* entry in that window). `elapsed()` is
        // saturating and never panics.
        let stale_pending: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.created_at.elapsed() > p.max_age.max(MAX_PENDING_AGE))
            .map(|(k, _)| k.clone())
            .collect();

        for aid in stale_pending {
            if let Some(pending) = self.pending.remove(&aid) {
                if let Some(session_list) = self.session_pending.get_mut(&pending.session_id) {
                    session_list.retain(|id| id != &aid);
                    if session_list.is_empty() {
                        self.session_pending.remove(&pending.session_id);
                    }
                }
            }
        }

        let stale_decisions: Vec<String> = self
            .decisions
            .iter()
            .filter(|(_, (_, _, ts))| ts.elapsed() > MAX_PENDING_AGE)
            .map(|(k, _)| k.clone())
            .collect();

        for aid in stale_decisions {
            self.decisions.remove(&aid);
        }
    }

    /// Expose the pool handle so callers can move `check_tool_call`'s DB rule
    /// lookup out of the HITL mutex — `agent::loop_` clones it out (a brief,
    /// non-blocking lock), runs the query *before* taking the mutex, then
    /// hands the rows to `check_tool_call_with_rules` under a short lock.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Check whether a tool call should proceed, be rejected, or need approval.
    ///
    /// Convenience wrapper that resolves the DB rules itself; see
    /// `check_tool_call_with_rules` for the lock-friendly path that takes
    /// pre-fetched rules.
    pub async fn check_tool_call(
        &mut self,
        app_id: &str,
        session_id: &str,
        tool_name: &str,
        args: &Value,
    ) -> HITLDecision {
        let rules = hitl_rules::list_rules_by_tool(&self.pool, app_id, tool_name)
            .await
            .unwrap_or_default();
        self.check_tool_call_with_rules(session_id, tool_name, args, &rules)
    }

    /// The synchronous core of `check_tool_call`, with the DB rules already
    /// loaded. Does no `.await` of its own, so a caller can run it under a
    /// short-lived lock without holding that lock across a database round
    /// trip (which previously serialized every concurrent tool call in a
    /// session behind the shared HITL mutex).
    pub fn check_tool_call_with_rules(
        &mut self,
        session_id: &str,
        tool_name: &str,
        args: &Value,
        rules: &[hitl_rules::HITLRuleRow],
    ) -> HITLDecision {
        let args_str = serde_json::to_string(args).unwrap_or_default();

        // Check auto-reject patterns
        for pattern in &self.config.auto_reject_patterns {
            if args_str.contains(pattern.as_str()) || tool_name.contains(pattern.as_str()) {
                return HITLDecision {
                    action: "rejected".to_string(),
                    reason: Some(format!(
                        "Tool call matched auto-reject pattern: {}",
                        pattern
                    )),
                    pending_action_id: None,
                    from_default_policy: false,
                };
            }
        }

        // A tool whose call is itself a question for the user. Ahead of the
        // allow patterns and stored rules on purpose: an "always allow" saved
        // against it would silently answer the question. Not marked
        // `from_default_policy`, so neither the app's auto-approval nor a
        // delegate's `tool_allow` can answer it either.
        if is_always_ask(tool_name, &self.config) {
            let decision =
                self.create_pending(session_id, tool_name, args, "asks for your decision");
            if let Some(id) = decision.pending_action_id.as_deref() {
                self.set_pending_max_age(id, ALWAYS_ASK_TIMEOUT);
            }
            return decision;
        }

        // Check always-allow patterns.
        //
        // Tool name only -- deliberately not `args_str`. Matching the
        // serialized arguments meant any call whose *payload* happened to
        // contain an allow-listed substring skipped approval entirely: a
        // pattern of "read" would wave through a shell command whose text
        // mentioned reading. Auto-reject above still matches both, because
        // over-rejecting is a nuisance and over-allowing is a breach.
        for pattern in &self.config.always_allow_patterns {
            if tool_name.contains(pattern.as_str()) {
                return HITLDecision {
                    action: "always_allow".to_string(),
                    reason: None,
                    pending_action_id: None,
                    from_default_policy: false,
                };
            }
        }

        // Check DB rules
        if let Some(rule) = Self::match_rule(rules, &args_str) {
            return match rule.decision.as_str() {
                "reject" => HITLDecision {
                    action: "rejected".to_string(),
                    reason: Some(format!(
                        "DB rule prevents this tool call: {}",
                        rule.args_pattern.as_deref().unwrap_or(tool_name)
                    )),
                    pending_action_id: None,
                    from_default_policy: false,
                },
                "allow" | "always_allow" => HITLDecision {
                    action: "proceed".to_string(),
                    reason: None,
                    pending_action_id: None,
                    from_default_policy: false,
                },
                // Fail CLOSED, matching `record_decision`'s catch-all. A
                // decision string this code does not recognize is a rule it
                // cannot honor; approving the call anyway turns an unreadable
                // policy into a permissive one, which is the wrong direction
                // for a gate whose whole job is to withhold consent.
                other => {
                    tracing::warn!(
                        decision = other,
                        tool_name,
                        "unrecognized HITL rule decision; requiring approval"
                    );
                    let mut d = self.create_pending(
                        session_id,
                        tool_name,
                        args,
                        &format!(
                            "matches a stored rule with an unrecognized decision ('{other}'), so it cannot be applied automatically"
                        ),
                    );
                    if let Some(id) = d.pending_action_id.as_deref() {
                        if let Some(p) = self.pending.get_mut(id) {
                            p.escalated = true;
                        }
                    }
                    d.from_default_policy = false;
                    d
                }
            };
        }

        // Apply default policy.
        //
        // Everything above was a decision *about this tool*: a pattern, a rule
        // the user stored, a rule that could not be parsed. Reaching here means
        // none existed, so what follows is the fallback for an undecided call.
        // That is marked on the decision (`from_default_policy`) because an
        // unattended run treats the two cases differently -- see the field's
        // own doc comment.
        let mut decision = match self.config.default_policy.as_str() {
            "auto_allow" => HITLDecision {
                action: "proceed".to_string(),
                reason: None,
                pending_action_id: None,
                from_default_policy: false,
            },
            "auto_reject" => HITLDecision {
                action: "rejected".to_string(),
                reason: Some(
                    "Default policy is auto-reject for unclassified tool calls".to_string(),
                ),
                pending_action_id: None,
                from_default_policy: false,
            },
            _ => self.create_pending(session_id, tool_name, args, "requires human approval"),
        };
        decision.from_default_policy = true;
        decision
    }

    /// Force-escalate a tool call to need approval (used by sandbox).
    pub fn force_approval(
        &mut self,
        session_id: &str,
        tool_name: &str,
        args: &Value,
    ) -> HITLDecision {
        self.force_approval_because(
            session_id,
            tool_name,
            args,
            "wants to touch a path outside this session's allowed directories",
        )
    }

    /// [`force_approval`](Self::force_approval) with the reason the person is
    /// shown: what a shell command reaches, in words (`agent::shell_scope`).
    pub fn force_approval_because(
        &mut self,
        session_id: &str,
        tool_name: &str,
        args: &Value,
        reason: &str,
    ) -> HITLDecision {
        let decision = self.create_pending(session_id, tool_name, args, reason);
        if let Some(id) = decision.pending_action_id.as_deref() {
            if let Some(p) = self.pending.get_mut(id) {
                p.escalated = true;
            }
        }
        decision
    }

    /// Ask because the chat's provider must (`agent::access`). `once`: the
    /// call reaches somewhere no saved answer could describe, so it is
    /// escalated like any other. Otherwise a client may offer to save the
    /// answer, though never give it itself.
    pub fn ask_for_access(
        &mut self,
        session_id: &str,
        tool_name: &str,
        args: &Value,
        capability: &str,
        reason: &str,
        once: bool,
    ) -> HITLDecision {
        let decision = self.create_pending(session_id, tool_name, args, reason);
        if let Some(id) = decision.pending_action_id.as_deref() {
            if let Some(p) = self.pending.get_mut(id) {
                p.escalated = once;
                p.access = Some(capability.to_string());
                if capability == crate::google::SERVER {
                    // As the event says it: a sentence about the model, "wants
                    // to".
                    p.reason = Some(reason.to_string());
                }
            }
        }
        decision
    }

    /// Record whose saved answers a pending call's "always allow" joins.
    pub fn set_pending_scope(&mut self, action_id: &str, scope: Option<String>) {
        if let Some(p) = self.pending.get_mut(action_id) {
            p.scope = scope;
        }
    }

    /// Record the names a pending call's "always allow" is saved under.
    pub fn set_pending_rules(&mut self, action_id: &str, rules: Vec<String>) {
        if let Some(p) = self.pending.get_mut(action_id) {
            p.rules = rules;
        }
    }

    /// Record what a client should show for a pending call.
    pub fn set_pending_card(&mut self, action_id: &str, card: Value) {
        if let Some(p) = self.pending.get_mut(action_id) {
            p.card = Some(card);
        }
    }

    fn create_pending(
        &mut self,
        session_id: &str,
        tool_name: &str,
        args: &Value,
        reason: &str,
    ) -> HITLDecision {
        self.sweep_stale();
        let action_id = uuid::Uuid::new_v4().to_string();
        let full_reason = format!("Tool '{}' {}", tool_name, reason);
        let pending = PendingAction {
            action_id: action_id.clone(),
            session_id: session_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_args: args.clone(),
            created_at: Instant::now(),
            created_at_utc: Utc::now(),
            max_age: MAX_PENDING_AGE,
            escalated: false,
            reason: Some(full_reason.clone()),
            access: None,
            scope: None,
            rules: Vec::new(),
            card: None,
        };
        self.pending.insert(action_id.clone(), pending);
        self.session_pending
            .entry(session_id.to_string())
            .or_default()
            .push(action_id.clone());

        HITLDecision {
            action: "needs_approval".to_string(),
            reason: Some(full_reason),
            pending_action_id: Some(action_id),
            from_default_policy: false,
        }
    }

    /// Record a human decision for a pending action.
    /// Record a user's decision, mutating only in-memory state (the `/approve`
    /// route holds the shared mutex around this call — never a DB `.await`
    /// under that lock, otherwise every concurrent tool call's HITL check
    /// serializes behind a storage round-trip). Returns the decision plus the
    /// `always_allow` rule to persist, so the caller can perform that one
    /// async side-effect OUTSIDE the lock.
    ///
    /// `message` is the user's own words, passed on to the model: what to
    /// change for `revise`, optionally why for `reject`.
    pub fn record_decision(
        &mut self,
        action_id: &str,
        decision: &str,
        message: Option<&str>,
    ) -> (HITLDecision, Vec<String>) {
        let pending = match self.pending.remove(action_id) {
            Some(p) => p,
            None => {
                return (
                    HITLDecision {
                        action: "rejected".to_string(),
                        reason: Some(format!("No pending action found: {}", action_id)),
                        pending_action_id: None,
                        from_default_policy: false,
                    },
                    Vec::new(),
                );
            }
        };

        if let Some(session_list) = self.session_pending.get_mut(&pending.session_id) {
            session_list.retain(|id| id != action_id);
            if session_list.is_empty() {
                self.session_pending.remove(&pending.session_id);
            }
        }

        let decision = match decision {
            // Another word for it, which the waiting call need not know.
            "proceed" => "allow",
            // A question the provider's permissions put for this call alone:
            // the yes counts once, whatever was sent, and nothing is saved.
            "always_allow" if pending.escalated && pending.access.is_some() => "allow",
            d => d,
        };
        let message = message
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| m.chars().take(MAX_MESSAGE_CHARS).collect::<String>());
        self.decisions.insert(
            action_id.to_string(),
            (decision.to_string(), message.clone(), Instant::now()),
        );

        match decision {
            "reject" => (
                HITLDecision {
                    action: "rejected".to_string(),
                    reason: Some(format!("User rejected tool call '{}'", pending.tool_name)),
                    pending_action_id: None,
                    from_default_policy: false,
                },
                Vec::new(),
            ),
            "always_allow" => (
                HITLDecision {
                    action: "always_allow".to_string(),
                    reason: None,
                    pending_action_id: None,
                    from_default_policy: false,
                },
                if pending.rules.is_empty() {
                    vec![pending.tool_name]
                } else {
                    pending.rules
                },
            ),
            // Not run: the user's message goes back to the model as the
            // call's result, so it can change the call and ask again.
            "revise" => (
                HITLDecision {
                    action: "revise".to_string(),
                    reason: message,
                    pending_action_id: None,
                    from_default_policy: false,
                },
                Vec::new(),
            ),
            "allow" | "proceed" => (
                HITLDecision {
                    action: "proceed".to_string(),
                    reason: None,
                    pending_action_id: None,
                    from_default_policy: false,
                },
                Vec::new(),
            ),
            // An unrecognized decision string must fail CLOSED — the old
            // catch-all mapped it to "proceed", silently approving the call.
            other => (
                HITLDecision {
                    action: "rejected".to_string(),
                    reason: Some(format!(
                        "Unknown decision '{other}' — expected one of \
                         allow/proceed/always_allow/reject/revise"
                    )),
                    pending_action_id: None,
                    from_default_policy: false,
                },
                Vec::new(),
            ),
        }
    }

    /// Persist an `always_allow` rule for `tool_name` — the DB half of a
    /// recorded `always_allow` decision, run by the caller AFTER releasing
    /// the shared mutex (see `record_decision`). `args_pattern` narrows the
    /// rule to matching calls; `None` covers every call to the tool.
    pub async fn persist_allow_rule(
        &self,
        app_id: &str,
        tool_name: &str,
        args_pattern: Option<&str>,
    ) {
        if let Err(e) = hitl_rules::upsert_rule(
            &self.pool,
            app_id,
            tool_name,
            args_pattern,
            "always_allow",
            None,
        )
        .await
        {
            tracing::error!("Failed to insert always_allow rule: {}", e);
        }
    }

    /// Consume the resolved decision for an action, with the user's message.
    pub fn pop_decision(&mut self, action_id: &str) -> Option<(String, Option<String>)> {
        self.decisions
            .remove(action_id)
            .map(|(decision, message, _)| (decision, message))
    }

    /// Let a pending action wait longer than the default before the sweep
    /// drops it: the waiter's own timeout.
    pub fn set_pending_max_age(&mut self, action_id: &str, max_age: Duration) {
        if let Some(p) = self.pending.get_mut(action_id) {
            p.max_age = max_age;
        }
    }

    /// Get pending approvals for a session.
    /// Every pending action, across sessions. The caller scopes it.
    pub fn all_pending(&self) -> Vec<PendingAction> {
        self.pending.values().cloned().collect()
    }

    pub fn get_pending_approvals(&self, session_id: &str) -> Vec<PendingAction> {
        self.session_pending
            .get(session_id)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| self.pending.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Cancel all pending actions for a session, returning the action ids
    /// that were dropped so the caller can also drain whatever it keyed by
    /// them (the agent's `hitl_notifies` map).
    pub fn cancel_pending(&mut self, session_id: &str) -> Vec<String> {
        let Some(action_ids) = self.session_pending.remove(session_id) else {
            return Vec::new();
        };
        for aid in &action_ids {
            self.pending.remove(aid);
            // A decision that raced in just as the turn was cancelled has no
            // waiter left to consume it; leaving it behind would resolve an
            // unrelated later action that happened to reuse the id.
            self.decisions.remove(aid);
        }
        action_ids
    }

    /// `sweep_stale`, exposed for the pending-approvals route: without a
    /// sweep on read, `GET /api/chat/{id}/pending` could keep advertising an
    /// approval whose waiter is long gone, since the sweep otherwise only
    /// runs when some *other* tool call creates a new pending action.
    pub fn sweep_stale_now(&mut self) {
        self.sweep_stale();
    }

    /// Remove a single pending action plus any decision already recorded for
    /// it. Used when a paused tool call's approval wait *times out*: the
    /// pending record must not linger for `sweep_stale` to find an hour
    /// later (the pending-approvals API would show an approval no waiter
    /// will ever honor), and a decision racing in after the timeout must not
    /// resolve a call that has already failed closed.
    pub fn remove_pending(&mut self, action_id: &str) {
        if let Some(pending) = self.pending.remove(action_id) {
            if let Some(session_list) = self.session_pending.get_mut(&pending.session_id) {
                session_list.retain(|id| id != action_id);
                if session_list.is_empty() {
                    self.session_pending.remove(&pending.session_id);
                }
            }
        }
        self.decisions.remove(action_id);
    }

    fn match_rule(
        rules: &[hitl_rules::HITLRuleRow],
        args_str: &str,
    ) -> Option<hitl_rules::HITLRuleRow> {
        // Most-specific-match-wins: a rule with a (longer) `args_pattern`
        // beats an earlier catch-all (NULL pattern) rule for the same tool.
        // The old loop returned the FIRST rule whose pattern matched — so an
        // "always allow this tool, any args" row registered earlier shadowed
        // a later `^rm ` / `^git reset --hard` reject rule. Sort by
        // specificity so `^rm ` beats NULL regardless of insert order.
        let mut ranked: Vec<&hitl_rules::HITLRuleRow> = rules.iter().collect();
        ranked.sort_by_key(|r| {
            let specificity = r.args_pattern.as_deref().map(str::len).unwrap_or(0);
            std::cmp::Reverse(specificity)
        });

        for rule in ranked {
            let Some(pattern) = &rule.args_pattern else {
                // Catch-all: with the ranking above this only wins when no
                // more-specific rule matched, which is the intended semantics.
                return Some(rule.clone());
            };

            let cached = match Self::compiled_regex(pattern) {
                Some(re) => re.is_match(args_str),
                None => args_str.contains(pattern),
            };
            if cached {
                return Some(rule.clone());
            }
        }
        None
    }

    /// Compile `pattern` once and reuse the result. Invalid patterns (rare;
    /// the UI validates before insert) degrade to a substring match, same as
    /// the legacy behavior.
    fn compiled_regex(pattern: &str) -> Option<regex::Regex> {
        let mut cache = REGEX_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(compiled) = cache.get(pattern) {
            return compiled.clone();
        }
        // Keyed by a user-supplied rule pattern, so give it a ceiling rather
        // than trusting the rule count to stay small. Clearing wholesale (as
        // opposed to evicting one entry) keeps this branch trivial; it costs a
        // recompile of each live pattern on the next call and can only be
        // reached by a user with hundreds of distinct HITL rules.
        if cache.len() >= REGEX_CACHE_MAX {
            cache.clear();
        }
        let compiled = regex::Regex::new(pattern).ok();
        cache.insert(pattern.to_string(), compiled.clone());
        compiled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pending_action_to_dict() {
        let action = PendingAction {
            action_id: "test-1".to_string(),
            session_id: "sess-1".to_string(),
            tool_name: "read_file".to_string(),
            tool_args: json!({"path": "/test.txt"}),
            created_at: Instant::now(),
            created_at_utc: Utc::now(),
            max_age: MAX_PENDING_AGE,
            escalated: false,
            reason: None,
            access: None,
            scope: None,
            rules: Vec::new(),
            card: None,
        };
        let dict = action.to_dict();
        assert_eq!(
            dict.get("action_id").and_then(|v| v.as_str()),
            Some("test-1")
        );
        assert_eq!(
            dict.get("tool_name").and_then(|v| v.as_str()),
            Some("read_file")
        );
    }

    #[test]
    fn test_hitl_decision_to_dict() {
        let decision = HITLDecision {
            action: "needs_approval".to_string(),
            reason: Some("Test reason".to_string()),
            pending_action_id: Some("action-1".to_string()),
            from_default_policy: false,
        };
        let dict = decision.to_dict();
        assert_eq!(
            dict.get("action").and_then(|v| v.as_str()),
            Some("needs_approval")
        );
        assert_eq!(
            dict.get("reason").and_then(|v| v.as_str()),
            Some("Test reason")
        );
    }

    fn rule_row(pattern: Option<&str>, decision: &str) -> hitl_rules::HITLRuleRow {
        hitl_rules::HITLRuleRow {
            app_id: "app-a".to_string(),
            scope: None,
            id: 0,
            tool_name: "tool".to_string(),
            args_pattern: pattern.map(|s| s.to_string()),
            decision: decision.to_string(),
            created_at: Some(Utc::now()),
        }
    }

    #[test]
    fn match_rule_specific_beats_catch_all() {
        // A catch-all registered FIRST must not shadow a later, more-specific
        // reject rule for the same tool.
        let rules = vec![
            rule_row(None, "always_allow"),
            rule_row(Some("rm -rf"), "reject"),
            rule_row(Some("git reset --hard"), "reject"),
        ];
        let matched = HITLManager::match_rule(&rules, r#"{"command": "rm -rf /tmp/x"}"#).unwrap();
        assert_eq!(matched.decision, "reject");
        assert_eq!(matched.args_pattern.as_deref(), Some("rm -rf"));
    }

    #[test]
    fn match_rule_longest_specific_wins() {
        let rules = vec![
            rule_row(Some("git reset"), "reject"),
            rule_row(Some("git reset --hard"), "always_allow"),
        ];
        let matched =
            HITLManager::match_rule(&rules, r#"{"command": "git reset --hard"}"#).unwrap();
        assert_eq!(matched.decision, "always_allow");
    }

    #[test]
    fn match_rule_catch_all_wins_when_nothing_specific_matches() {
        let rules = vec![rule_row(None, "reject")];
        let matched = HITLManager::match_rule(&rules, r#"{"command": "echo hi"}"#).unwrap();
        assert_eq!(matched.decision, "reject");
    }

    /// The shape an app records for "always allow this command" from an
    /// approval prompt: a regex over the serialized args, anchored on the
    /// command's opening. It must allow that command with any arguments and
    /// nothing else.
    #[test]
    fn a_command_prefix_rule_allows_only_that_command() {
        let rules = vec![rule_row(Some(r#""command":\s*"git status"#), "always_allow")];
        for args in [r#"{"command":"git status"}"#, r#"{"command": "git status --short"}"#] {
            assert!(HITLManager::match_rule(&rules, args).is_some(), "{args}");
        }
        for args in [r#"{"command":"git push"}"#, r#"{"command":"echo git status"}"#] {
            assert!(HITLManager::match_rule(&rules, args).is_none(), "{args}");
        }
    }

    #[test]
    fn match_rule_no_match_returns_none() {
        let rules = vec![rule_row(Some("rm -rf"), "reject")];
        assert!(HITLManager::match_rule(&rules, r#"{"command": "echo hi"}"#).is_none());
    }

    // `from_default_policy` is what lets an unattended run (a specialist) tell
    // "nobody has decided anything about this tool" apart from "the user
    // decided this needs a human". Getting it wrong in either direction is a
    // real fault: false where it should be true breaks every specialist that
    // uses a tool, true where it should be false lets a delegate walk past a
    // rule the user stored. See `agent::loop_`'s pre-authorization branch.

    #[tokio::test]
    async fn undecided_call_is_marked_as_coming_from_the_default_policy() {
        let mut m = test_manager().await;
        let d = m.check_tool_call_with_rules("s1", "lean_web_search", &json!({}), &[]);
        assert_eq!(d.action, "needs_approval");
        assert!(
            d.from_default_policy,
            "no pattern and no rule matched, so this is the undecided case"
        );
    }

    #[tokio::test]
    async fn a_stored_rule_is_never_marked_as_the_default_policy() {
        let mut m = test_manager().await;
        for decision in ["reject", "always_allow"] {
            let rules = vec![rule_row(None, decision)];
            let d = m.check_tool_call_with_rules("s1", "tool", &json!({}), &rules);
            assert!(
                !d.from_default_policy,
                "{decision} rule produced {} but claimed to be the default policy",
                d.action
            );
        }
    }

    #[tokio::test]
    async fn an_unparseable_rule_needs_approval_without_claiming_the_default_policy() {
        // Fails closed, and must keep failing closed for an unattended run:
        // a rule this code cannot honor is still a rule the user stored.
        let mut m = test_manager().await;
        let rules = vec![rule_row(None, "sometimes-maybe")];
        let d = m.check_tool_call_with_rules("s1", "tool", &json!({}), &rules);
        assert_eq!(d.action, "needs_approval");
        assert!(!d.from_default_policy);
    }

    #[tokio::test]
    async fn an_auto_reject_pattern_is_never_marked_as_the_default_policy() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let config = HITLConfig {
            auto_reject_patterns: vec!["rm -rf".to_string()],
            ..HITLConfig::default()
        };
        let mut m = HITLManager::new(pool, config);
        let d = m.check_tool_call_with_rules("s1", "shell", &json!({"command": "rm -rf /"}), &[]);
        assert_eq!(d.action, "rejected");
        assert!(!d.from_default_policy);
    }

    #[tokio::test]
    async fn a_containment_escalation_is_never_marked_as_the_default_policy() {
        // `force_approval` is the sandbox saying a path is out of bounds. An
        // unattended run must refuse it, not pre-authorize it, so this flag
        // has to stay false however the call was classified beforehand.
        let mut m = test_manager().await;
        let d = m.force_approval("s1", "lean_file_read", &json!({"path": "/etc/shadow"}));
        assert_eq!(d.action, "needs_approval");
        assert!(!d.from_default_policy);
    }

    async fn test_manager() -> HITLManager {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        HITLManager::new(pool, HITLConfig::default())
    }

    fn pending_at(action_id: &str, session_id: &str, created_at: Instant) -> PendingAction {
        PendingAction {
            action_id: action_id.to_string(),
            session_id: session_id.to_string(),
            tool_name: "tool".to_string(),
            tool_args: json!({}),
            created_at,
            created_at_utc: Utc::now(),
            max_age: MAX_PENDING_AGE,
            escalated: false,
            reason: None,
            access: None,
            scope: None,
            rules: Vec::new(),
            card: None,
        }
    }

    /// Regression: `sweep_stale` computed its cutoff as
    /// `Instant::now() - MAX_PENDING_AGE`, which panics on any host whose
    /// uptime is under an hour (`Instant` is boot-relative). The per-entry
    /// `elapsed()` compare must never panic, must keep fresh entries, and
    /// must still sweep genuinely old ones.
    #[tokio::test]
    async fn sweep_stale_never_panics_and_keeps_fresh_entries() {
        let mut mgr = test_manager().await;
        // Fresh entry — must survive.
        mgr.pending.insert(
            "fresh".into(),
            pending_at("fresh", "sess-1", Instant::now()),
        );
        // An entry whose timestamp is "in the future" relative to now (the
        // shape the boot-relative edge effectively takes) — `elapsed()`
        // saturates to 0, so it must survive without panicking.
        mgr.pending.insert(
            "future".into(),
            pending_at("future", "sess-1", Instant::now() + Duration::from_secs(60)),
        );
        mgr.session_pending
            .insert("sess-1".into(), vec!["fresh".into(), "future".into()]);

        // A genuinely old entry — only constructible when the host has
        // enough uptime to subtract from; skip that half of the assertion
        // otherwise (exactly the environment that used to panic).
        let old = Instant::now().checked_sub(Duration::from_secs(7200));
        if let Some(old_instant) = old {
            mgr.pending
                .insert("old".into(), pending_at("old", "sess-1", old_instant));
            mgr.session_pending
                .get_mut("sess-1")
                .unwrap()
                .push("old".into());
        }

        mgr.sweep_stale();

        assert!(mgr.pending.contains_key("fresh"));
        assert!(mgr.pending.contains_key("future"));
        if old.is_some() {
            assert!(!mgr.pending.contains_key("old"));
        }
    }

    /// Regression: an unrecognized decision string used to fall through the
    /// catch-all to "proceed" — silently approving the tool call. It must
    /// fail closed instead.
    #[tokio::test]
    async fn record_decision_rejects_an_unknown_decision_string() {
        let mut mgr = test_manager().await;
        let decision = mgr.create_pending("sess-1", "tool", &json!({}), "test");
        let action_id = decision.pending_action_id.unwrap();

        let (outcome, rule) = mgr.record_decision(&action_id, "definitely-not-a-decision", None);
        assert_eq!(outcome.action, "rejected");
        assert!(
            outcome
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("Unknown decision"),
            "reason should name the bad input, got {:?}",
            outcome.reason
        );
        assert!(rule.is_empty());

        // The explicit approvals still map the way the route relies on.
        let decision = mgr.create_pending("sess-1", "tool", &json!({}), "test");
        let action_id = decision.pending_action_id.unwrap();
        let (outcome, _) = mgr.record_decision(&action_id, "allow", None);
        assert_eq!(outcome.action, "proceed");

        let decision = mgr.create_pending("sess-1", "tool", &json!({}), "test");
        let action_id = decision.pending_action_id.unwrap();
        let (outcome, rule) = mgr.record_decision(&action_id, "always_allow", None);
        assert_eq!(outcome.action, "always_allow");
        assert_eq!(rule, ["tool"]);

        // One answer can cover several things, each saved under its own name.
        let decision = mgr.create_pending("sess-1", "tool", &json!({}), "test");
        let action_id = decision.pending_action_id.unwrap();
        mgr.set_pending_rules(&action_id, vec!["a".into(), "b".into()]);
        assert_eq!(mgr.record_decision(&action_id, "always_allow", None).1, ["a", "b"]);
    }

    /// `remove_pending` backs the approval-timeout path in `agent::loop_`:
    /// the pending record and any racing decision must both be gone.
    #[tokio::test]
    async fn remove_pending_clears_the_record_and_any_racing_decision() {
        let mut mgr = test_manager().await;
        let decision = mgr.create_pending("sess-1", "tool", &json!({}), "test");
        let action_id = decision.pending_action_id.unwrap();
        // A decision that raced in just before the timeout fired.
        mgr.decisions
            .insert(action_id.clone(), ("allow".to_string(), None, Instant::now()));

        mgr.remove_pending(&action_id);

        assert!(mgr.get_pending_approvals("sess-1").is_empty());
        assert!(mgr.pop_decision(&action_id).is_none());
    }

    #[tokio::test]
    async fn an_answer_to_a_question_asked_each_time_is_never_saved() {
        let mut mgr = test_manager().await;
        for (once, saved) in [(true, 0), (false, 1)] {
            let id = mgr
                .ask_for_access("s", "google_mail_send", &json!({}), "google", "asks", once)
                .pending_action_id
                .unwrap();
            let (decision, rules) = mgr.record_decision(&id, "always_allow", None);
            assert_eq!(rules.len(), saved);
            assert_eq!(
                decision.action,
                if once { "proceed" } else { "always_allow" }
            );
            let kept = mgr.pop_decision(&id).unwrap().0;
            assert_eq!(kept, if once { "allow" } else { "always_allow" });
        }
    }

    /// A plan-approval tool asks every time: a stored "always allow" and an
    /// allow pattern must not answer for the user, and the decision is never
    /// the default policy's, so no auto-approval can take it either.
    #[tokio::test]
    async fn an_always_ask_tool_beats_allow_rules_and_patterns() {
        let mut mgr = test_manager().await;
        mgr.config.always_allow_patterns = vec!["propose".into()];
        let rules = vec![rule_row(None, "always_allow")];
        let d = mgr.check_tool_call_with_rules("sess-1", "propose_schedule", &json!({}), &rules);
        assert_eq!(d.action, "needs_approval");
        assert!(!d.from_default_policy);
        let id = d.pending_action_id.unwrap();
        let pending = mgr.get_pending_approvals("sess-1");
        assert_eq!(pending[0].max_age, ALWAYS_ASK_TIMEOUT);
        assert_eq!(pending[0].action_id, id);
    }

    #[tokio::test]
    async fn configured_always_ask_tools_are_honoured() {
        let mut mgr = test_manager().await;
        mgr.config.default_policy = "auto_allow".into();
        mgr.config.always_ask_tools = vec!["deploy".into()];
        let d = mgr.check_tool_call_with_rules("s", "deploy", &json!({}), &[]);
        assert_eq!(d.action, "needs_approval");
        let d = mgr.check_tool_call_with_rules("s", "deploy_preview", &json!({}), &[]);
        assert_eq!(d.action, "proceed", "exact names only");
    }

    #[tokio::test]
    async fn a_revise_keeps_the_users_message_for_the_waiter() {
        let mut mgr = test_manager().await;
        let id = mgr
            .create_pending("sess-1", "propose_schedule", &json!({}), "t")
            .pending_action_id
            .unwrap();
        let (d, rule) = mgr.record_decision(&id, "revise", Some("  add radio drama "));
        assert_eq!(d.action, "revise");
        assert!(rule.is_empty());
        assert_eq!(
            mgr.pop_decision(&id),
            Some(("revise".to_string(), Some("add radio drama".to_string())))
        );
    }

    #[tokio::test]
    async fn a_long_checkpoint_outlives_the_ordinary_sweep() {
        let mut mgr = test_manager().await;
        let mut old = pending_at("a1", "s", Instant::now() - Duration::from_secs(7200));
        old.max_age = ALWAYS_ASK_TIMEOUT;
        mgr.pending.insert("a1".into(), old);
        mgr.session_pending.insert("s".into(), vec!["a1".into()]);
        mgr.sweep_stale_now();
        assert_eq!(mgr.get_pending_approvals("s").len(), 1);
    }
}
