use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde_json::Value;

use crate::models::mcp::{ToolDefinition, ToolResultImage};

/// Ported from `mcp/tools.py`: byte-based (not char-based) truncation limit.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 100 * 1024;

/// Total base64 image bytes preserved from one tool result, and the max number
/// of image parts. Images bypass `MAX_TOOL_OUTPUT_BYTES` (that caps *text*) but
/// still need a bound so a tool returning a wall of large images can't blow the
/// model's context. Extras past either limit are dropped.
pub const MAX_TOOL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOOL_IMAGES: usize = 4;
pub const TRUNCATION_MESSAGE: &str =
    "[Output truncated at 100KB. Use server-specific pagination to retrieve full data.]";

/// Accumulates extracted content parts, stopping once the 100 KB output cap
/// is reached. Extraction used to build the *whole* joined string and only
/// then truncate, so a 500 MB tool result was materialized twice over before
/// 99.98% of it was thrown away. Callers still run the joined result through
/// `truncate_output`, which appends the truncation notice — this only bounds
/// what gets copied on the way there.
struct CappedJoin {
    out: String,
    /// Total bytes seen, including what was dropped, so the caller can still
    /// report a truthful `output_size_bytes`.
    seen: usize,
    full: bool,
}

impl CappedJoin {
    fn new() -> Self {
        Self {
            out: String::new(),
            seen: 0,
            full: false,
        }
    }

    fn push(&mut self, piece: &str) {
        self.seen = self.seen.saturating_add(piece.len());
        if self.full {
            return;
        }
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        // One byte past the cap is enough for `truncate_output` to notice.
        let room = (MAX_TOOL_OUTPUT_BYTES + 1).saturating_sub(self.out.len());
        if piece.len() <= room {
            self.out.push_str(piece);
        } else {
            // Cut on a char boundary at or below `room`.
            let mut end = room.min(piece.len());
            while end > 0 && !piece.is_char_boundary(end) {
                end -= 1;
            }
            self.out.push_str(&piece[..end]);
            self.full = true;
        }
    }

    /// `(joined_text, total_bytes_before_capping)`
    fn finish(self) -> (String, usize) {
        (self.out, self.seen)
    }
}

/// Truncate `content` to `MAX_TOOL_OUTPUT_BYTES` UTF-8 *bytes* (matching
/// Python's byte-based limit, not a char-based one). Returns `(content, was_truncated)`.
pub fn truncate_output(content: &str) -> (String, bool) {
    let bytes = content.as_bytes();
    if bytes.len() <= MAX_TOOL_OUTPUT_BYTES {
        return (content.to_string(), false);
    }
    // On a char boundary: a byte cut through a multi-byte character used to
    // end the text in a replacement character.
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    let head = &content[..end];
    // A cut JSON result no longer parses, and its fields after the cut are
    // gone: say so, so the model does not read the start as the whole.
    let note = if head.trim_start().starts_with('{') {
        "\n[The JSON result above was cut off here; it is not complete.]"
    } else {
        ""
    };
    (format!("{head}{note}\n{TRUNCATION_MESSAGE}"), true)
}

/// Extract text from a `tools/call` JSON-RPC result's `content` array — used
/// by the hand-rolled SSE transport, which deals in raw JSON like the Python
/// reference does. Ported exactly from `_extract_content`: text parts pass
/// through as-is, resource parts are stringified, everything else is dropped.
pub fn extract_content_from_json(content: &Value) -> String {
    extract_content_from_json_sized(content).0
}

/// As `extract_content_from_json`, also reporting the pre-cap byte total so
/// callers can record a truthful `output_size_bytes`.
pub fn extract_content_from_json_sized(content: &Value) -> (String, usize) {
    let Some(parts) = content.as_array() else {
        return (String::new(), 0);
    };
    let mut join = CappedJoin::new();
    for part in parts {
        if let Some(s) = part.as_str() {
            join.push(s);
            continue;
        }
        match part.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    join.push(text);
                }
            }
            Some("resource") => {
                if let Some(resource) = part.get("resource") {
                    join.push(&resource.to_string());
                }
            }
            _ => {}
        }
    }
    join.finish()
}

/// Image content parts (`RawContent::Image`) from an rmcp `CallToolResult`,
/// bounded by `MAX_TOOL_IMAGES` / `MAX_TOOL_IMAGE_BYTES`. Text extraction drops
/// these (they aren't text); this is the parallel channel that keeps them so the
/// agent loop can feed them to a vision model. Only the stdio rmcp path carries
/// images today (the servers Kitty bundles); the SSE/JSON path does not.
pub fn extract_images_from_rmcp(content: &[rmcp::model::Content]) -> Vec<ToolResultImage> {
    let mut images = Vec::new();
    let mut total = 0usize;
    for part in content {
        if images.len() >= MAX_TOOL_IMAGES {
            break;
        }
        if let rmcp::model::RawContent::Image(img) = &part.raw {
            let bytes = img.data.len();
            if total.saturating_add(bytes) > MAX_TOOL_IMAGE_BYTES {
                continue;
            }
            total += bytes;
            images.push(ToolResultImage {
                data: img.data.clone(),
                mime_type: img.mime_type.clone(),
            });
        }
    }
    images
}

/// Same extraction rules as `extract_content_from_json`, for rmcp's typed
/// `CallToolResult.content` (used by the stdio/streamable_http paths).
pub fn extract_content_from_rmcp(content: &[rmcp::model::Content]) -> String {
    extract_content_from_rmcp_sized(content).0
}

/// As `extract_content_from_rmcp`, also reporting the pre-cap byte total.
pub fn extract_content_from_rmcp_sized(content: &[rmcp::model::Content]) -> (String, usize) {
    let mut join = CappedJoin::new();
    for part in content {
        match &part.raw {
            rmcp::model::RawContent::Text(t) => join.push(&t.text),
            rmcp::model::RawContent::Resource(r) => {
                join.push(
                    &serde_json::to_value(r)
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                );
            }
            _ => {}
        }
    }
    join.finish()
}

/// Compiled-validator cache, keyed by `(server_id, tool name)`.
///
/// `jsonschema::validator_for` compiles the whole schema graph, and this used
/// to run on *every* tool invocation — synchronously, on a tokio worker
/// thread, immediately before the call itself. Tool schemas are fixed for the
/// lifetime of a server connection, so the compile is pure repeat work.
///
/// The stored fingerprint is what makes this safe without any invalidation
/// path: a reconnected server that re-registers a tool under the same name
/// with a *different* schema simply misses on the fingerprint and recompiles.
/// There is nothing to remember to clear (the same reasoning as `kitty-tools`'
/// extract-once document cache, which keys on the file's identity rather than
/// tracking invalidation).
/// `(server_id, tool name)` -> `(schema fingerprint, compiled validator)`.
type ValidatorCache = DashMap<(String, String), (u64, Arc<jsonschema::Validator>)>;

static VALIDATOR_CACHE: Lazy<ValidatorCache> = Lazy::new(DashMap::new);

fn schema_fingerprint(schema: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    // `Value` is not `Hash`; this walks it in place, where serializing it
    // first allocated the whole schema's text on every call.
    hash_value(schema, &mut hasher);
    hasher.finish()
}

fn hash_value(v: &Value, h: &mut DefaultHasher) {
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, b).hash(h),
        Value::Number(n) => (2u8, n.to_string()).hash(h),
        Value::String(s) => (3u8, s).hash(h),
        Value::Array(a) => {
            (4u8, a.len()).hash(h);
            for x in a {
                hash_value(x, h);
            }
        }
        Value::Object(m) => {
            (5u8, m.len()).hash(h);
            for (k, x) in m {
                k.hash(h);
                hash_value(x, h);
            }
        }
    }
}

/// `None` when the schema will not compile — callers fail open, matching the
/// long-standing lenient behaviour documented on `validate_tool_args`.
fn compiled_validator(tool: &ToolDefinition) -> Option<Arc<jsonschema::Validator>> {
    let key = (tool.server_id.clone(), tool.name.clone());
    let fingerprint = schema_fingerprint(&tool.input_schema);
    if let Some(hit) = VALIDATOR_CACHE.get(&key) {
        if hit.0 == fingerprint {
            return Some(hit.1.clone());
        }
    }
    let validator = Arc::new(jsonschema::validator_for(&tool.input_schema).ok()?);
    VALIDATOR_CACHE.insert(key, (fingerprint, validator.clone()));
    Some(validator)
}

/// Compiled validators for schemas that are not attached to a tool, keyed by
/// the schema's own fingerprint.
///
/// Separate from `VALIDATOR_CACHE`, which is keyed by `(server_id, tool_name)`
/// — a response schema has neither. Same reason for existing though: a
/// pipeline sends the same schema thousands of times, and compiling it per
/// request would dominate the cost of a small extraction.
static SCHEMA_CACHE: Lazy<DashMap<u64, Arc<jsonschema::Validator>>> = Lazy::new(DashMap::new);

/// A compiled validator for an arbitrary schema, or `None` if it will not
/// compile.
///
/// Callers fail open on `None`, matching `validate_tool_args`. Note this must
/// not use `jsonschema::validate`, which *panics* on a schema it cannot
/// compile and would unwind the whole turn task.
pub fn validator_for(schema: &Value) -> Option<Arc<jsonschema::Validator>> {
    let fingerprint = schema_fingerprint(schema);
    if let Some(hit) = SCHEMA_CACHE.get(&fingerprint) {
        return Some(hit.clone());
    }
    let validator = Arc::new(jsonschema::validator_for(schema).ok()?);
    SCHEMA_CACHE.insert(fingerprint, validator.clone());
    Some(validator)
}

/// Validate `args` against a tool's JSON Schema (`input_schema`), mirroring
/// Python's `validate_tool_args` — a no-op if the schema is empty/absent, and
/// fails open (treats as valid) if the schema itself is malformed, matching
/// Python's lenient behavior rather than rejecting the call outright.
///
/// The malformed-schema branch must NOT use `jsonschema::validate`: it
/// *panics* on a schema it can't compile, unwinding the whole turn task.
/// The JSON types a schema node allows (`"type": "integer"` or
/// `"type": ["integer", "null"]`, also through `anyOf`/`oneOf` branches).
fn schema_types(schema: &Value) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    collect_schema_types(schema, &mut out);
    out
}

fn collect_schema_types<'a>(schema: &'a Value, out: &mut Vec<&'a str>) {
    match schema.get("type") {
        Some(Value::String(t)) => out.push(t),
        Some(Value::Array(ts)) => out.extend(ts.iter().filter_map(Value::as_str)),
        _ => {}
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = schema.get(key) {
            for b in branches {
                collect_schema_types(b, out);
            }
        }
    }
}

/// Whether [`coerce_value`] could change anything in `value`: a read-only
/// walk, so the common call (nothing to convert, often a 30 KB `content`)
/// is not deep-cloned just to find that out.
fn may_coerce(schema: &Value, value: &Value) -> bool {
    match value {
        Value::String(_) => {
            let types = schema_types(schema);
            !types.is_empty() && !types.contains(&"string")
        }
        Value::Object(map) => {
            let types = schema_types(schema);
            if !types.is_empty() && types.iter().all(|t| *t == "string" || *t == "null") {
                return true;
            }
            let Some(Value::Object(props)) = schema.get("properties") else {
                return false;
            };
            map.iter()
                .any(|(k, v)| props.get(k).is_some_and(|sub| may_coerce(sub, v)))
        }
        Value::Array(items) => schema
            .get("items")
            .is_some_and(|item| items.iter().any(|v| may_coerce(item, v))),
        _ => false,
    }
}

/// A scalar the model sent as text, converted to the type the schema asks
/// for: `"200"` for an integer, `"0.5"` for a number, `"true"` for a
/// boolean. `None` when the schema accepts a string anyway, or the text does
/// not read cleanly as the wanted type.
fn coerce_scalar(schema: &Value, text: &str) -> Option<Value> {
    let types = schema_types(schema);
    if types.is_empty() || types.contains(&"string") {
        return None;
    }
    let t = text.trim();
    if types.contains(&"integer") {
        if let Ok(n) = t.parse::<i64>() {
            return Some(Value::from(n));
        }
        // "200.0" is still a whole number.
        if let Ok(f) = t.parse::<f64>() {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 {
                return Some(Value::from(f as i64));
            }
        }
    }
    if types.contains(&"number") {
        if let Ok(f) = t.parse::<f64>() {
            if f.is_finite() {
                return serde_json::Number::from_f64(f).map(Value::Number);
            }
        }
    }
    if types.contains(&"boolean") {
        match t.to_ascii_lowercase().as_str() {
            "true" => return Some(Value::Bool(true)),
            "false" => return Some(Value::Bool(false)),
            _ => {}
        }
    }
    None
}

/// A list or object the model sent as JSON text (`"sheets": "[{...}]"`),
/// parsed, when the schema wants that and not a string. Qwen does this with
/// large arguments; in the A/B benchmark one such call failed validation,
/// was echoed back whole, and ended the turn at the context limit.
fn coerce_json_text(schema: &Value, text: &str) -> Option<Value> {
    let types = schema_types(schema);
    if types.contains(&"string") {
        return None;
    }
    let t = text.trim();
    let wanted = if t.starts_with('[') {
        "array"
    } else if t.starts_with('{') {
        "object"
    } else {
        return None;
    };
    if !types.contains(&wanted) {
        return None;
    }
    let v: Value = serde_json::from_str(t).ok()?;
    (v.is_array() == (wanted == "array") && (v.is_array() || v.is_object())).then_some(v)
}

/// Coerce `value` toward `schema` in place: object properties and array
/// items are walked, and a string where the schema wants a number, an
/// integer or a boolean is converted when it reads cleanly as one. Returns
/// whether anything changed.
fn coerce_value(schema: &Value, value: &mut Value) -> bool {
    match value {
        Value::String(s) => {
            if let Some(mut v) = coerce_json_text(schema, s) {
                coerce_value(schema, &mut v);
                *value = v;
                return true;
            }
            match coerce_scalar(schema, s) {
                Some(v) => {
                    *value = v;
                    true
                }
                None => false,
            }
        }
        Value::Object(map) => {
            // A step or item the schema wants as text, sent as a record
            // (`{"text": "Draft the summary", "done": false}`): its text.
            // Qwen does this with plan steps, and every such call failed.
            let types = schema_types(schema);
            if !types.is_empty() && types.iter().all(|t| *t == "string" || *t == "null") {
                let text = ["text", "step", "description", "title", "content", "task", "name"]
                    .iter()
                    .find_map(|k| map.get(*k).and_then(Value::as_str))
                    .map(str::to_string);
                if let Some(t) = text {
                    *value = Value::String(t);
                    return true;
                }
                return false;
            }
            let Some(Value::Object(props)) = schema.get("properties") else {
                return false;
            };
            let mut changed = false;
            for (key, v) in map.iter_mut() {
                if let Some(sub) = props.get(key) {
                    changed |= coerce_value(sub, v);
                }
            }
            changed
        }
        Value::Array(items) => {
            let Some(item_schema) = schema.get("items") else {
                return false;
            };
            let mut changed = false;
            for v in items.iter_mut() {
                changed |= coerce_value(item_schema, v);
            }
            changed
        }
        _ => false,
    }
}

/// `args` with numbers and booleans the model sent as text converted to the
/// types `tool`'s schema declares, or `None` when nothing needed converting.
///
/// Several open models (Qwen among them) quote every number: `"limit":
/// "200"`. Strict validation refused every such call, and the model, never
/// learning, could not page through a document at all. Converting first
/// keeps validation strict for real mistakes ("abc" for an integer still
/// fails) while accepting the common habit; the converted arguments are what
/// the tool server receives, since its own parsing is just as strict.
pub fn coerce_tool_args(tool: &ToolDefinition, args: &Value) -> Option<Value> {
    if !args.is_object() || tool.input_schema.get("properties").is_none() {
        return None;
    }
    if !may_coerce(&tool.input_schema, args) {
        return None;
    }
    let mut out = args.clone();
    coerce_value(&tool.input_schema, &mut out).then_some(out)
}

/// When a field the schema expects to be an array or object arrives as a
/// string that looks like JSON (`"["` / `"{"`) but fails to parse, return a
/// concise diagnostic naming the field and the exact `serde_json` line/column
/// error — instead of letting schema validation echo the raw truncated JSON
/// payload back into the context.
pub fn json_string_parse_hint(tool: &ToolDefinition, args: &Value) -> Option<String> {
    let props = tool.input_schema.get("properties")?.as_object()?;
    let obj = args.as_object()?;
    for (key, value) in obj {
        let Some(text) = value.as_str() else { continue };
        let Some(schema) = props.get(key) else { continue };
        let types = schema_types(schema);
        if types.contains(&"string") {
            continue;
        }
        let t = text.trim();
        let wanted = if t.starts_with('[') {
            "array"
        } else if t.starts_with('{') {
            "object"
        } else {
            continue;
        };
        if !types.contains(&wanted) {
            continue;
        }
        if let Err(e) = serde_json::from_str::<Value>(t) {
            return Some(format!(
                "Field '{key}' expected a JSON {wanted}, but its text failed to parse at \
                 line {}, column {}: {e}. Pass '{key}' directly as a JSON {wanted} (not a \
                 quoted string), or for large spreadsheets write data to a file and pass \
                 csv_path/rows_path.",
                e.line(),
                e.column()
            ));
        }
    }
    None
}

/// Compile via `validator_for` and fail open on a compile error — the real
/// gate is the connect-time compile check in `mcp::client::refresh_tools`,
/// which refuses to register such a tool in the first place.
pub fn validate_tool_args(tool: &ToolDefinition, args: &Value) -> Result<(), String> {
    let is_empty_schema = match &tool.input_schema {
        Value::Null => true,
        Value::Object(m) => m.is_empty(),
        _ => false,
    };
    if is_empty_schema {
        return Ok(());
    }
    let Some(validator) = compiled_validator(tool) else {
        return Ok(());
    };
    match validator.validate(args) {
        Ok(()) => Ok(()),
        Err(e) => {
            let path = e.instance_path.to_string();
            let path = if path.is_empty() {
                "root".to_string()
            } else {
                path
            };
            let hint = json_text_hint(&e.instance);
            Err(format!(
                "{path} -> {}{hint}",
                clip_middle(&e.to_string(), 400)
            ))
        }
    }
}

/// For a value sent as JSON text that does not parse (so coercion could not
/// turn it into the list or record the schema wants): where it breaks. In
/// the A/B benchmark a 30 KB `sheets` argument was refused with only "is not
/// of type array", and the model never found out why.
fn json_text_hint(value: &Value) -> String {
    let Value::String(text) = value else {
        return String::new();
    };
    let t = text.trim_start();
    if !(t.starts_with('[') || t.starts_with('{')) {
        return String::new();
    }
    let Err(err) = serde_json::from_str::<Value>(text) else {
        return ". It was sent as JSON text inside a string. Send it as JSON itself, not inside a string.".to_string();
    };
    let near = text
        .lines()
        .nth(err.line().saturating_sub(1))
        .map(|line| {
            let chars: Vec<char> = line.chars().collect();
            let at = err.column().saturating_sub(1).min(chars.len());
            let from = at.saturating_sub(40);
            let to = (at + 20).min(chars.len());
            chars[from..to].iter().collect::<String>()
        })
        .unwrap_or_default();
    format!(
        ". It was sent as JSON text that does not parse: {err}, near `{near}`. Send it as \
         JSON itself, not inside a string; if it is large, send it in smaller calls."
    )
}

/// The validator's message quotes the offending value whole, which for a
/// large argument is the whole argument again; keep its start and its end
/// (where the reason is, e.g. `is not of type "array"`).
fn clip_middle(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max / 2).collect();
    let tail: String = text.chars().skip(n - max / 2).collect();
    format!("{head} … ({} characters left out) … {tail}", n - max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_with(schema: Value) -> ToolDefinition {
        ToolDefinition {
            name: "t".into(),
            description: String::new(),
            input_schema: schema,
            server_id: "s".into(),
        }
    }

    #[test]
    fn numbers_and_booleans_sent_as_text_are_converted() {
        let tool = tool_with(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "limit": {"type": ["integer", "null"]},
                "offset": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
                "ratio": {"type": "number"},
                "deep": {"type": "boolean"},
                "pages": {"type": "array", "items": {"type": "integer"}},
                "opts": {"type": "object", "properties": {"count": {"type": "integer"}}}
            }
        }));
        let args = json!({
            "path": "200", "limit": "200", "offset": " 10 ", "ratio": "0.5", "deep": "True",
            "pages": ["1", 2], "opts": {"count": "5.0"}
        });
        let fixed = coerce_tool_args(&tool, &args).expect("something converted");
        assert_eq!(
            fixed,
            json!({
                "path": "200", "limit": 200, "offset": 10, "ratio": 0.5, "deep": true,
                "pages": [1, 2], "opts": {"count": 5}
            })
        );
        assert!(validate_tool_args(&tool, &fixed).is_ok());
        // Real mistakes still fail validation.
        let bad = json!({"limit": "lots"});
        assert!(coerce_tool_args(&tool, &bad).is_none());
        assert!(validate_tool_args(&tool, &bad).is_err());
        // Nothing to convert: None, so the original goes through untouched.
        assert!(coerce_tool_args(&tool, &json!({"limit": 3})).is_none());
    }

    #[test]
    fn truncate_output_leaves_short_content_untouched() {
        let (content, truncated) = truncate_output("hello");
        assert_eq!(content, "hello");
        assert!(!truncated);
    }

    #[test]
    fn truncate_output_truncates_long_content_by_bytes() {
        let long = "a".repeat(MAX_TOOL_OUTPUT_BYTES + 100);
        let (content, truncated) = truncate_output(&long);
        assert!(truncated);
        assert!(content.contains(TRUNCATION_MESSAGE));
        assert!(content.len() < long.len());
    }

    #[test]
    fn extract_content_from_json_joins_text_and_resource_parts() {
        let content = json!([
            {"type": "text", "text": "hello"},
            {"type": "resource", "resource": {"uri": "file:///x"}},
            {"type": "image", "data": "..."},
            "bare string"
        ]);
        let out = extract_content_from_json(&content);
        assert!(out.contains("hello"));
        assert!(out.contains("file:///x"));
        assert!(out.contains("bare string"));
    }

    #[test]
    fn lists_and_objects_sent_as_json_text_are_parsed() {
        let tool = tool_with(json!({
            "type": "object",
            "properties": {
                "sheets": {"type": "array", "items": {"type": "object", "properties": {"n": {"type": "integer"}}}},
                "opts": {"type": ["object", "null"]},
                "note": {"type": "string"}
            }
        }));
        let args = json!({"sheets": "[{\"n\": \"3\"}]", "opts": " {\"a\": 1}", "note": "[1]"});
        let fixed = coerce_tool_args(&tool, &args).expect("converted");
        assert_eq!(fixed, json!({"sheets": [{"n": 3}], "opts": {"a": 1}, "note": "[1]"}));
        // Not JSON, or the wrong shape: left for validation to refuse.
        assert!(coerce_tool_args(&tool, &json!({"sheets": "[oops"})).is_none());
        assert!(coerce_tool_args(&tool, &json!({"sheets": "{\"a\": 1}"})).is_none());
    }

    #[test]
    fn a_record_where_text_is_wanted_gives_its_text() {
        let tool = tool_with(json!({
            "type": "object",
            "properties": {"steps": {"type": ["array", "null"], "items": {"type": "string"}}}
        }));
        let args = json!({"steps": [{"text": "Read the data", "done": true}, "Write it up", {"i": 2, "description": "Check"}]});
        let fixed = coerce_tool_args(&tool, &args).expect("converted");
        assert_eq!(fixed, json!({"steps": ["Read the data", "Write it up", "Check"]}));
        assert!(coerce_tool_args(&tool, &json!({"steps": [{"i": 1}]})).is_none());
    }

    #[test]
    fn a_long_invalid_argument_is_not_echoed_whole() {
        let tool = tool_with(json!({"type": "object", "properties": {"rows": {"type": "array"}}}));
        let err = validate_tool_args(&tool, &json!({"rows": "x".repeat(30_000)})).unwrap_err();
        assert!(err.len() < 600, "{}", err.len());
        assert!(err.contains("is not of type"), "{err}");
    }

    #[test]
    fn json_text_that_does_not_parse_says_where() {
        let tool = tool_with(json!({
            "type": "object",
            "properties": {"sheets": {"type": "array"}}
        }));
        let bad = json!({"sheets": "[{\"name\": \"Data\", \"rows\": [[1, 2] [3]]}]"});
        let err = validate_tool_args(&tool, &bad).unwrap_err();
        assert!(err.contains("does not parse"), "{err}");
        assert!(err.contains("near `"), "{err}");
        // A plain wrong type says only that.
        let err = validate_tool_args(&tool, &json!({"sheets": "Data"})).unwrap_err();
        assert!(!err.contains("does not parse"), "{err}");
    }

    #[test]
    fn validate_tool_args_noop_on_empty_schema() {
        let tool = ToolDefinition {
            name: "t".into(),
            description: "".into(),
            input_schema: json!({}),
            server_id: "s".into(),
        };
        assert!(validate_tool_args(&tool, &json!({"anything": 1})).is_ok());
    }

    #[test]
    fn validate_tool_args_rejects_mismatched_args() {
        let tool = ToolDefinition {
            name: "t".into(),
            description: "".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
            server_id: "s".into(),
        };
        assert!(validate_tool_args(&tool, &json!({})).is_err());
        assert!(validate_tool_args(&tool, &json!({"path": "/tmp"})).is_ok());
    }

    /// Regression: `jsonschema::validate` *panics* on a schema it can't
    /// compile (e.g. `"type": 123`), unwinding the whole turn task. The call
    /// path must fail open instead — the connect-time compile check in
    /// `mcp::client::refresh_tools` is the real gate.
    #[test]
    fn validate_tool_args_fails_open_without_panicking_on_an_uncompilable_schema() {
        let tool = ToolDefinition {
            name: "t".into(),
            description: "".into(),
            input_schema: json!({"type": 123}),
            server_id: "s".into(),
        };
        assert!(validate_tool_args(&tool, &json!({"anything": 1})).is_ok());
    }
}
