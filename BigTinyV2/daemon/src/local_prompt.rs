//! What the two local summarizer runtimes share: the window they are given,
//! and how a request becomes one prompt and one schema.

use serde_json::Value;

/// The context window a local summarizer runs with. Compaction sizes its
/// chunks to it when one is present. LFM3's LiteRT bundle is built for exactly
/// this window, and llama.cpp is started with it.
pub const LOCAL_WINDOW_TOKENS: i32 = 32_768;

/// Room kept for the reply when checking a prompt against the window, and the
/// most a reply may run to.
pub const LOCAL_REPLY_TOKENS: i32 = 4_096;

/// Flatten the chat messages + an explicit schema instruction into a single
/// user prompt. The runtime applies the model's own chat template around it.
pub fn render_prompt(messages: &[Value], schema: &Value) -> String {
    let mut out = String::new();
    for m in messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
        if !content.is_empty() {
            out.push_str(role);
            out.push_str(": ");
            out.push_str(content);
            out.push_str("\n\n");
        }
    }
    out.push_str(&format!(
        "Respond with JSON only, matching this schema:\n{}",
        serde_json::to_string(schema).unwrap_or_else(|_| "{}".into())
    ));
    out
}

/// `schema` with every object that lists its `properties` closed
/// (`additionalProperties: false`) unless it says otherwise.
///
/// Under constrained decoding an open object lets the grammar accept another
/// key after the last real one, so a small model keeps going (invented keys,
/// numbers, its own reasoning in a key) until the output cap, instead of
/// closing the object. Seen with LFM3 on llguidance. A map such as
/// `active_artifacts` declares its own `additionalProperties` and is left
/// alone.
pub fn closed_schema(schema: &Value) -> Value {
    fn close(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if map.contains_key("properties") && !map.contains_key("additionalProperties") {
                    map.insert("additionalProperties".into(), Value::Bool(false));
                }
                for child in map.values_mut() {
                    close(child);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(close),
            _ => {}
        }
    }
    let mut schema = schema.clone();
    close(&mut schema);
    schema
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_prompt_includes_schema_and_messages() {
        let p = render_prompt(
            &[json!({"role":"user","content":"hi"})],
            &json!({"type":"object"}),
        );
        assert!(p.contains("user: hi"));
        assert!(p.contains("JSON only"));
    }

    #[test]
    fn constrained_schemas_close_their_objects_but_not_maps() {
        let closed = closed_schema(&json!({
            "type": "object",
            "properties": {
                "art": {"type": "object", "additionalProperties": {"type": "string"}},
                "ids": {"type": "object", "properties": {"paths": {"type": "array"}}}
            }
        }));
        assert_eq!(closed["additionalProperties"], json!(false));
        assert_eq!(
            closed["properties"]["ids"]["additionalProperties"],
            json!(false)
        );
        assert_eq!(
            closed["properties"]["art"]["additionalProperties"],
            json!({"type": "string"})
        );
    }
}
