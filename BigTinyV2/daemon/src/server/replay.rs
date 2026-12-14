//! Per-turn event buffers, so a client can rejoin a stream it dropped.
//!
//! # Why this exists now
//!
//! In V1 a turn's events went to exactly one consumer and were gone once sent.
//! That was defensible while every turn had a live client holding the stream:
//! lose the connection and the turn was cancelled anyway.
//!
//! Detached jobs break that assumption — work now outlives its submitter — so a
//! client needs a way back to a turn already in progress. This is the buffer
//! that makes `Last-Event-ID` and `GET /api/chat/{id}/stream` possible.
//!
//! **This reverses an earlier decision.** Fan-out was originally out of scope
//! on the grounds that each app owns its own sessions and a second `/send`
//! correctly 409s. That reasoning was about two clients *starting* work; it
//! says nothing about one client rejoining work already running, which is
//! exactly what a detached job requires.
//!
//! # What is and is not replayable
//!
//! Structural events -- tool calls, errors, status, terminal frames -- are
//! buffered unconditionally: they are what a resuming client needs to
//! reconstruct state, and they are small and rare.
//!
//! Text deltas are best-effort. The SSE send path already drops non-final
//! `LlmDelta`/`ReasoningDelta` under queue pressure rather than stalling the
//! turn, so a dropped delta was never recoverable in the first place; buffering
//! them unboundedly would only move the memory problem. A resuming client is
//! told when text was lost rather than handed a silently incomplete
//! transcript -- a gap it knows about can be repaired by reading the
//! transcript, one it does not know about cannot.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use super::events::{SSEEvent, SSEEventType};

/// Events retained per turn.
///
/// Sized for a rejoin after a brief drop, not for replaying a whole turn from
/// nothing: a resuming client that has fallen further behind than this reads
/// the transcript instead, which is the durable record either way.
const BUFFER_CAPACITY: usize = 512;

/// Bytes retained per turn. The event count alone did not bound memory: a
/// structural event carries a whole tool result, so 512 of them could be tens
/// of MB for a single session.
const BUFFER_MAX_BYTES: usize = 4 * 1024 * 1024;

/// How long a finished turn's tail stays replayable. Long enough for a client
/// that dropped at the end of a turn to come back for it; after that the
/// transcript is the record, and the buffer is memory nobody will read.
const FINISHED_TTL: Duration = Duration::from_secs(10 * 60);

/// One event, with the id a client resumes from.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub id: u64,
    pub event: SSEEvent,
}

/// Roughly what an event costs to hold: its serialized size, plus the
/// per-entry overhead.
fn event_bytes(event: &SSEEvent) -> usize {
    serde_json::to_vec(event).map(|v| v.len()).unwrap_or(0) + 64
}

struct TurnBuffer {
    events: VecDeque<(Recorded, usize)>,
    bytes: usize,
    /// When the terminal frame was recorded, for [`FINISHED_TTL`].
    finished_at: Option<Instant>,
    next_id: u64,
    /// Text deltas dropped rather than buffered, so a resuming client can be
    /// told its transcript has a hole.
    dropped_deltas: u64,
    /// Set once a terminal frame is recorded. A resuming client can then be
    /// served the tail and closed immediately rather than waiting on a turn
    /// that has already finished.
    finished: bool,
    /// A watched turn ([`ReplayBuffers::begin_watched`]): text deltas are
    /// kept, so someone following it sees the model write.
    keep_text: bool,
    /// A watched turn's text since its last step boundary (a model call's
    /// end or a tool call): what a watcher joining now has missed of the
    /// step under way, since the transcript holds only finished steps.
    partial: String,
}

impl TurnBuffer {
    fn new() -> Self {
        Self {
            events: VecDeque::with_capacity(64),
            bytes: 0,
            finished_at: None,
            next_id: 1,
            dropped_deltas: 0,
            finished: false,
            keep_text: false,
            partial: String::new(),
        }
    }
}

/// Whether an event must survive for a resuming client to make sense of the
/// turn.
///
/// Deltas are the only best-effort class; everything else changes what the
/// client believes about the turn's state.
fn is_structural(event: &SSEEvent) -> bool {
    !matches!(
        event.event_type,
        SSEEventType::LlmDelta | SSEEventType::ReasoningDelta
    ) || event.is_last
}

/// Live turn buffers, keyed by session.
#[derive(Default)]
pub struct ReplayBuffers {
    turns: DashMap<String, TurnBuffer>,
}

impl ReplayBuffers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start (or restart) a session's buffer. Called when a turn begins, and
    /// also where expired buffers are swept: buffers only accumulate as turns
    /// start, so sweeping here keeps the total bounded without a timer.
    pub fn begin(&self, session_id: &str) {
        self.sweep_expired(FINISHED_TTL);
        self.turns.insert(session_id.to_string(), TurnBuffer::new());
    }

    /// Start a buffer for a turn that runs with no client of its own (a
    /// cartridge stage) and that someone may open to watch: its text is kept
    /// as well. The caller sends deltas coalesced, so the buffer's caps still
    /// hold minutes of a turn.
    pub fn begin_watched(&self, session_id: &str) {
        self.sweep_expired(FINISHED_TTL);
        let mut buf = TurnBuffer::new();
        buf.keep_text = true;
        self.turns.insert(session_id.to_string(), buf);
    }

    /// Where a watcher joining a running turn now starts: after the newest
    /// event held, with the step under way's text so far. `None` when no
    /// turn is running there.
    pub fn join_now(&self, session_id: &str) -> Option<JoinNow> {
        let buf = self.turns.get(session_id)?;
        if buf.finished {
            return None;
        }
        Some(JoinNow {
            last_id: buf.events.back().map(|(r, _)| r.id),
            partial: buf.partial.clone(),
        })
    }

    /// Drop the buffers of turns that finished longer than `ttl` ago.
    fn sweep_expired(&self, ttl: Duration) {
        self.turns
            .retain(|_, b| b.finished_at.is_none_or(|at| at.elapsed() < ttl));
    }

    /// `(buffers, bytes)` currently held, for the daemon's growth counters.
    pub fn usage(&self) -> (usize, usize) {
        self.turns
            .iter()
            .fold((0, 0), |(n, bytes), b| (n + 1, bytes + b.bytes))
    }

    /// Record an event and return the id assigned to it.
    ///
    /// Returns `None` when the event was not buffered, which is not a failure:
    /// text deltas are deliberately best-effort.
    pub fn record(&self, session_id: &str, event: &SSEEvent) -> Option<u64> {
        let mut buf = self.turns.get_mut(session_id)?;
        if buf.keep_text {
            match event.event_type {
                SSEEventType::LlmDelta => buf
                    .partial
                    .push_str(event.content.as_deref().unwrap_or_default()),
                SSEEventType::LlmStop | SSEEventType::ToolStart => buf.partial.clear(),
                _ => {}
            }
        } else if !is_structural(event) {
            // Counted, not stored. See the module docs.
            buf.dropped_deltas += 1;
            return None;
        }
        let id = buf.next_id;
        buf.next_id += 1;
        if event.is_last {
            buf.finished = true;
            buf.finished_at = Some(Instant::now());
        }
        let size = event_bytes(event);
        buf.bytes += size;
        buf.events.push_back((
            Recorded {
                id,
                event: event.clone(),
            },
            size,
        ));
        // Always keep the newest event (often the terminal frame), even when it
        // alone is over the byte cap.
        while buf.events.len() > 1
            && (buf.events.len() > BUFFER_CAPACITY || buf.bytes > BUFFER_MAX_BYTES)
        {
            if let Some((_, dropped)) = buf.events.pop_front() {
                buf.bytes -= dropped;
            }
        }
        Some(id)
    }

    /// Events after `last_id`, plus whether any text was lost.
    ///
    /// A `last_id` older than the buffer's oldest retained event yields
    /// `truncated = true`: the client is behind by more than the buffer holds,
    /// and must reconcile from the transcript rather than assume continuity.
    pub fn since(&self, session_id: &str, last_id: Option<u64>) -> Option<Replay> {
        let buf = self.turns.get(session_id)?;
        let oldest = buf.events.front().map(|(r, _)| r.id);

        let truncated = match (last_id, oldest) {
            // `last_id` comes straight off a client's `Last-Event-ID` header,
            // so `u64::MAX` is reachable input, and `last + 1` panics on it in
            // a debug build. Saturating there means "you are not behind",
            // which is the right reading: an id above everything retained
            // cannot be older than the oldest event held.
            (Some(last), Some(oldest)) => last.checked_add(1).is_some_and(|n| n < oldest),
            _ => false,
        };
        let events: Vec<Recorded> = match last_id {
            Some(last) => buf
                .events
                .iter()
                .filter(|(r, _)| r.id > last)
                .map(|(r, _)| r.clone())
                .collect(),
            None => buf.events.iter().map(|(r, _)| r.clone()).collect(),
        };
        Some(Replay {
            events,
            truncated,
            dropped_deltas: buf.dropped_deltas,
            finished: buf.finished,
        })
    }

    /// Whether a turn is buffered and still running.
    pub fn is_live(&self, session_id: &str) -> bool {
        self.turns
            .get(session_id)
            .map(|b| !b.finished)
            .unwrap_or(false)
    }

    /// Drop a session's buffer.
    ///
    /// Not called on turn end: a client that reconnects a moment after the
    /// turn finished still wants the tail. Buffers are replaced by the next
    /// `begin`, expire [`FINISHED_TTL`] after their turn ends, and are dropped
    /// when the session is.
    pub fn forget(&self, session_id: &str) {
        self.turns.remove(session_id);
    }
}

/// Where a watcher joins a running turn ([`ReplayBuffers::join_now`]).
#[derive(Debug)]
pub struct JoinNow {
    /// Follow from after this event; `None` when nothing is held yet.
    pub last_id: Option<u64>,
    /// The step under way's text so far.
    pub partial: String,
}

/// What a resuming client is given.
#[derive(Debug)]
pub struct Replay {
    pub events: Vec<Recorded>,
    /// The client is further behind than the buffer retains.
    pub truncated: bool,
    /// Text deltas dropped during the turn.
    pub dropped_deltas: u64,
    /// The turn has already produced its terminal frame.
    pub finished: bool,
}

impl Replay {
    /// Whether the client should be told its transcript has a gap.
    pub fn has_gap(&self) -> bool {
        self.truncated || self.dropped_deltas > 0
    }
}

/// Shared handle.
pub type SharedReplay = Arc<ReplayBuffers>;

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(text: &str) -> SSEEvent {
        SSEEvent::content(text)
    }

    #[test]
    fn a_watched_turn_keeps_its_text_and_is_joined_mid_step() {
        let b = ReplayBuffers::new();
        b.begin_watched("s");
        b.record("s", &delta("Thinking about "));
        b.record("s", &tool());
        b.record("s", &delta("The answer "));
        b.record("s", &delta("is 42"));
        let all = b.since("s", None).unwrap();
        assert_eq!(all.events.len(), 4, "deltas are kept");
        assert_eq!(all.dropped_deltas, 0);

        let join = b.join_now("s").unwrap();
        assert_eq!(join.last_id, Some(4));
        assert_eq!(join.partial, "The answer is 42", "only the step under way");

        let mut end = delta("");
        end.is_last = true;
        b.record("s", &end);
        assert!(b.join_now("s").is_none(), "nothing to join once it ends");

        b.begin("t");
        b.record("t", &delta("dropped"));
        assert_eq!(
            b.join_now("t").unwrap().partial,
            "",
            "a /send turn keeps no text"
        );
    }

    fn tool() -> SSEEvent {
        SSEEvent {
            event_type: SSEEventType::ToolStart,
            tool_name: Some("read_file".into()),
            ..Default::default()
        }
    }

    fn terminal() -> SSEEvent {
        SSEEvent {
            event_type: SSEEventType::SessionStatus,
            content: Some("Completed".into()),
            is_last: true,
            ..Default::default()
        }
    }

    #[test]
    fn structural_events_are_buffered_and_deltas_are_not() {
        let b = ReplayBuffers::new();
        b.begin("s1");

        assert_eq!(b.record("s1", &tool()), Some(1));
        assert_eq!(b.record("s1", &delta("hello")), None);
        assert_eq!(b.record("s1", &tool()), Some(2));

        let replay = b.since("s1", None).unwrap();
        assert_eq!(replay.events.len(), 2);
        assert_eq!(replay.dropped_deltas, 1);
        assert!(replay.has_gap(), "a dropped delta is a gap worth reporting");
    }

    #[test]
    fn a_final_delta_is_kept_because_it_is_terminal() {
        // `is_last` marks the frame a client needs to know the turn ended;
        // dropping it would leave a resuming client waiting forever.
        let b = ReplayBuffers::new();
        b.begin("s1");
        let mut last = delta("tail");
        last.is_last = true;
        assert_eq!(b.record("s1", &last), Some(1));
        assert!(b.since("s1", None).unwrap().finished);
    }

    #[test]
    fn resuming_returns_only_events_after_the_given_id() {
        let b = ReplayBuffers::new();
        b.begin("s1");
        for _ in 0..5 {
            b.record("s1", &tool());
        }
        let replay = b.since("s1", Some(3)).unwrap();
        assert_eq!(replay.events.len(), 2);
        assert_eq!(replay.events[0].id, 4);
        assert!(!replay.truncated);
    }

    #[test]
    fn falling_further_behind_than_the_buffer_is_reported_as_truncated() {
        // The client must reconcile from the transcript rather than assume the
        // events it never saw did not happen.
        let b = ReplayBuffers::new();
        b.begin("s1");
        for _ in 0..(BUFFER_CAPACITY + 50) {
            b.record("s1", &tool());
        }
        let replay = b.since("s1", Some(1)).unwrap();
        assert!(replay.truncated);
        assert!(replay.has_gap());
    }

    #[test]
    fn the_buffer_is_bounded() {
        let b = ReplayBuffers::new();
        b.begin("s1");
        for _ in 0..(BUFFER_CAPACITY * 3) {
            b.record("s1", &tool());
        }
        assert_eq!(b.since("s1", None).unwrap().events.len(), BUFFER_CAPACITY);
    }

    #[test]
    fn a_finished_turn_is_still_replayable() {
        // A client reconnecting just after the turn ended wants the tail, so
        // buffers are not dropped on completion.
        let b = ReplayBuffers::new();
        b.begin("s1");
        b.record("s1", &tool());
        b.record("s1", &terminal());

        assert!(!b.is_live("s1"));
        let replay = b.since("s1", None).unwrap();
        assert!(replay.finished);
        assert_eq!(replay.events.len(), 2);
    }

    #[test]
    fn a_new_turn_resets_the_buffer() {
        // Ids restart per turn, so a stale `Last-Event-ID` from a previous turn
        // cannot skip past the new one's events.
        let b = ReplayBuffers::new();
        b.begin("s1");
        for _ in 0..5 {
            b.record("s1", &tool());
        }
        b.begin("s1");
        assert_eq!(b.record("s1", &tool()), Some(1));
        assert_eq!(b.since("s1", None).unwrap().events.len(), 1);
    }

    #[test]
    fn the_buffer_is_bounded_by_bytes_too() {
        let b = ReplayBuffers::new();
        b.begin("s1");
        let big = SSEEvent {
            event_type: SSEEventType::ToolFinish,
            tool_result: Some("x".repeat(1024 * 1024)),
            ..Default::default()
        };
        for _ in 0..10 {
            b.record("s1", &big);
        }
        let (_, bytes) = b.usage();
        assert!(bytes <= BUFFER_MAX_BYTES, "held {bytes} bytes");
        assert!(b.since("s1", Some(1)).unwrap().truncated);
    }

    #[test]
    fn a_single_oversized_terminal_frame_is_still_kept() {
        let b = ReplayBuffers::new();
        b.begin("s1");
        let mut last = terminal();
        last.content = Some("x".repeat(BUFFER_MAX_BYTES + 1));
        b.record("s1", &last);
        assert!(b.since("s1", None).unwrap().finished);
    }

    #[test]
    fn finished_buffers_expire_but_live_ones_do_not() {
        let b = ReplayBuffers::new();
        b.begin("done");
        b.record("done", &terminal());
        b.begin("running");
        b.record("running", &tool());

        b.sweep_expired(Duration::ZERO);
        assert!(b.since("done", None).is_none(), "an expired tail is freed");
        assert!(b.is_live("running"), "a running turn is never swept");
        assert_eq!(b.usage().0, 1);
    }

    #[test]
    fn an_unknown_session_has_nothing_to_replay() {
        let b = ReplayBuffers::new();
        assert!(b.since("never-seen", None).is_none());
        assert!(!b.is_live("never-seen"));
        assert_eq!(b.record("never-seen", &tool()), None);
    }

    #[test]
    fn a_max_value_last_event_id_neither_panics_nor_reports_truncation() {
        // `Last-Event-ID` is a client-supplied header, so `u64::MAX` is
        // reachable input rather than a hypothetical. `last + 1` panicked on
        // it in debug builds -- a remote client could stop a turn's resume
        // path with one header.
        let b = ReplayBuffers::new();
        b.begin("s1");
        b.record("s1", &tool());

        let out = b.since("s1", Some(u64::MAX)).expect("buffer exists");
        assert!(!out.truncated, "an id above everything held is not behind");
        assert!(out.events.is_empty(), "nothing is newer than u64::MAX");
    }
}
