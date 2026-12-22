/// Per-turn LLM connection metrics.
#[derive(Debug, Clone, Default)]
pub struct TimingResult {
    pub ttfb_ms: f64,
    pub ttft_ms: f64,
    pub generation_ms: f64,
    pub total_tokens: i32,
    /// Generation speed for *this* provider call.
    ///
    /// Computed here rather than left to the caller because this is the only
    /// place that holds both halves of the right fraction. The frontend used
    /// to divide the turn's accumulated output tokens by its own wall clock
    /// minus this struct's `ttft_ms` — two spans with different origins
    /// covering different work, so context building, memory recall, DB writes
    /// and every tool call in the turn all landed in the denominator while
    /// the numerator described only the last LLM call. On a tool-using turn
    /// with a reasoning model that understated the real rate roughly
    /// threefold.
    pub tokens_per_second: Option<f64>,
    /// Reasoning tokens this response spent, for the per-run budget in
    /// `agent::loop_`.
    ///
    /// Measured rather than requested: only two dialects accept a budget on the
    /// wire, so the number that can actually be enforced everywhere is the one
    /// observed coming back. Taken from the provider's own
    /// `usage.reasoning_tokens` when it reports one, and otherwise counted from
    /// the reasoning stream with the real tokenizer.
    ///
    /// Covers *declared* reasoning only. A model that emits its thinking as
    /// ordinary content — or through a marker `TagSplitter` does not recognise
    /// — is invisible here, and bounded by `MAX_TURN_CONTENT_CHARS` instead.
    pub reasoning_tokens: i32,
    /// The reasoning text itself, stored with the assistant message it
    /// preceded so a reloaded conversation (and an export) can show it.
    pub reasoning_text: String,
    /// What that reasoning is sent back to the model as
    /// (`provider::reasoning_echo`); `None` when the provider takes none.
    pub reasoning_blocks: Option<Vec<serde_json::Value>>,
    /// The provider and model that actually answered this call -- after any
    /// failover, so not necessarily the session's pin.
    pub provider_id: Option<String>,
    pub model: Option<String>,
}

impl TimingResult {
    /// Fills in `tokens_per_second` from the fields already measured.
    ///
    /// `generation_ms - ttft_ms` is the decode window: time spent actually
    /// emitting tokens, excluding the wait for the first one (which is
    /// prompt processing and queueing, not generation). `None` when the
    /// window is degenerate or nothing was generated, so a caller never has
    /// to render a divide-by-zero.
    ///
    /// `output_deltas` is how many stream deltas carried output (content,
    /// reasoning or a tool call). With fewer than two, the whole reply
    /// arrived at once — a one-token answer, or a server that buffers —
    /// and the "window" is just the gap before the closing usage chunk, a
    /// few microseconds that turned one token into hundreds of thousands of
    /// tok/s. Below `MIN_DECODE_WINDOW_MS` the same burst effect applies
    /// even with several deltas, so no rate is reported then either.
    pub fn finalize_rate(&mut self, output_deltas: u32) {
        let decode_ms = self.generation_ms - self.ttft_ms;
        self.tokens_per_second =
            (output_deltas >= 2 && decode_ms >= MIN_DECODE_WINDOW_MS && self.total_tokens > 0)
                .then(|| f64::from(self.total_tokens) / (decode_ms / 1000.0));
    }
}

/// Shortest decode window a generation rate is computed over. Anything
/// shorter is a burst delivery, not a measurement of decoding.
const MIN_DECODE_WINDOW_MS: f64 = 50.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_uses_the_decode_window_not_the_whole_call() {
        // 100 tokens, 2s call, 1s of it waiting for the first token: 100 tok
        // over the 1s spent decoding, not over the full 2s.
        let mut t = TimingResult {
            ttft_ms: 1000.0,
            generation_ms: 2000.0,
            total_tokens: 100,
            ..Default::default()
        };
        t.finalize_rate(50);
        assert_eq!(t.tokens_per_second, Some(100.0));
    }

    #[test]
    fn a_degenerate_window_reports_nothing_rather_than_infinity() {
        for (ttft, generation, tokens, deltas) in [
            (2000.0, 2000.0, 100, 50), // no decode window at all
            (3000.0, 2000.0, 100, 50), // first token after the call "ended"
            (0.0, 1000.0, 0, 0),       // nothing generated
            // The reported bug: 1 token, the stream closing 2.2 µs after
            // it, shown as 454545.5 tok/s.
            (11_500.0, 11_500.002_2, 1, 1),
            (1000.0, 1010.0, 40, 40), // a burst: all output in 10 ms
            (1000.0, 2000.0, 40, 1),  // everything in one delta
        ] {
            let mut t = TimingResult {
                ttft_ms: ttft,
                generation_ms: generation,
                total_tokens: tokens,
                ..Default::default()
            };
            t.finalize_rate(deltas);
            assert_eq!(
                t.tokens_per_second, None,
                "{ttft}/{generation}/{tokens}/{deltas}"
            );
        }
    }
}
