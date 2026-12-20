//! What the model sees of a visualization result.
//!
//! A `generate_accessible_*` call returns the finished figure as
//! `html_payload`: the user's chat renders it (Kitty's `VisualizationCard`,
//! from the tool result event and, on reload, from the stored row). The model
//! has no use for the markup — it wrote the source — yet the payload sat in
//! every later request of the turn and of the chat: a chart is a few
//! kilobytes of SVG, a table a few of HTML.
//!
//! So the stored row keeps the whole result, and the model's copy says only
//! that the figure was shown, with its kind, title and any warnings. The cut
//! is a pure function of the stored text, so the prompt is the same on every
//! request and the cache holds.

use serde_json::{json, Value};

/// The model's copy of `content` when it is a visualization result (possibly
/// followed by notes the engine appended), or `None` to leave it as it is.
pub fn model_view(content: &str) -> Option<String> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with('{')
        || !content.contains("\"html_payload\"")
        || !content.contains("\"render_config\"")
    {
        return None;
    }
    // The result, then whatever notes the engine added after it.
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    let rest = &trimmed[stream.byte_offset()..];
    let obj = value.as_object()?;
    obj.get("html_payload")?.as_str()?;
    let config = obj.get("render_config")?;
    let mut view = json!({
        "status": obj.get("status").cloned().unwrap_or_else(|| json!("success")),
        "rendered": true,
        "kind": config.get("kind").cloned().unwrap_or(Value::Null),
        "title": config.get("title").cloned().unwrap_or(Value::Null),
        "note": "The figure is shown to the user in the chat; its markup is not repeated here.",
    });
    if let Some(w) = obj.get("warnings").filter(|w| !w.is_null()) {
        view["warnings"] = w.clone();
    }
    Some(format!("{view}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> String {
        serde_json::to_string_pretty(&json!({
            "status": "success",
            "render_config": {"target": "inline", "kind": "chart", "title": "Sales"},
            "html_payload": "<figure>".to_string() + &"x".repeat(5000) + "</figure>",
            "warnings": ["2 points off the axis"],
        }))
        .unwrap()
    }

    #[test]
    fn a_figure_becomes_a_stub_and_keeps_its_warnings_and_notes() {
        let full = format!("{}\n\n[note] a later note", payload());
        let view = model_view(&full).unwrap();
        assert!(view.len() < 400, "{view}");
        assert!(!view.contains("<figure>"));
        assert!(view.contains("\"kind\":\"chart\""));
        assert!(view.contains("\"title\":\"Sales\""));
        assert!(view.contains("2 points off the axis"));
        assert!(view.ends_with("\n\n[note] a later note"));
        // Deterministic, so a reloaded row gives the same prompt.
        assert_eq!(model_view(&full).unwrap(), view);
    }

    #[test]
    fn anything_else_is_left_alone() {
        assert!(model_view("plain text").is_none());
        assert!(model_view(r#"{"status":"success","data":1}"#).is_none());
        assert!(model_view(r#"{"html_payload": 3, "render_config": {}}"#).is_none());
        assert!(model_view(r#"{"html_payload": "<b>"#).is_none());
    }
}
