//! Tool calls cut off by the output limit.
//!
//! When a reply reaches the provider's output limit while the model is still
//! writing a tool call, the call's arguments end mid-string and do not parse.
//! The provider stream marks such a call `{"__error": …}` and keeps what did
//! arrive under [`PARTIAL_KEY`]; [`take_partials`] moves that out of the call
//! before it is saved, so the history never carries it.
//!
//! What the model was told used to be the parser's own words, "EOF while
//! parsing a string at line 1 column 35802". In Kitty's chats one write in
//! seven ended that way, and the model, not knowing it had hit a limit, sent
//! the same whole file again: five times in a row in one chat, minutes of
//! generation each. Now a cut-off call is either kept, or explained:
//!
//! - A write to a new file, or an append, keeps what arrived
//!   ([`salvage`]): the content received up to its last complete line is
//!   written by the tool as usual (through the same folder checks and
//!   approvals), and the model is told where it stops, so it continues with
//!   an append instead of starting over. Never a write that would replace an
//!   existing file: that would cut the file short.
//! - Anything else is not run, and the model is told why and to send less
//!   per call ([`cut_off_message`]).

use serde_json::{json, Map, Value};
use std::collections::HashMap;

use crate::provider::base::ToolCall;

/// Where the provider stream keeps the unparseable arguments of a call.
pub const PARTIAL_KEY: &str = "__partial";

/// The kitty-tools writes whose cut-off content can be kept.
pub const SALVAGEABLE_TOOLS: [&str; 2] = ["lean_file_write", "lean_file_append"];

/// The size a model is asked to keep one call's content under: well inside
/// the ~8,000-token output limits seen in practice.
const PART_CHARS: &str = "20,000";

/// Remove each call's partial arguments, returning them by call id.
/// Take any raw partial arguments out of `calls` before they are saved, keyed
/// by call index (so local servers that omit or reuse `call.id` never collide).
pub fn take_partials_indexed(calls: &mut [ToolCall]) -> HashMap<usize, String> {
    let mut out = HashMap::new();
    for (idx, call) in calls.iter_mut().enumerate() {
        let partial = call
            .function
            .get_mut("arguments")
            .and_then(Value::as_object_mut)
            .and_then(|args| args.remove(PARTIAL_KEY));
        if let Some(Value::String(raw)) = partial {
            out.insert(idx, raw);
        }
    }
    out
}

pub fn take_partials(calls: &mut [ToolCall]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for call in calls {
        let partial = call
            .function
            .get_mut("arguments")
            .and_then(Value::as_object_mut)
            .and_then(|args| args.remove(PARTIAL_KEY));
        if let Some(Value::String(raw)) = partial {
            out.insert(call.id.clone(), raw);
        }
    }
    out
}

/// Whether an `__error` text is a cut-off rather than malformed JSON: the
/// step ended on the output limit, or the arguments simply stop.
pub fn looks_cut_off(error: &str, step_hit_limit: bool) -> bool {
    step_hit_limit || error.contains("EOF while parsing") || error.contains("expected ident")
}

/// What the model is told about a cut-off call that was not run.
pub fn cut_off_message(tool_name: &str, received_chars: usize, exists: bool) -> String {
    // Follows "Tool {name} call failed: " (`execute_one_tool_call`).
    let mut msg = format!(
        "the reply reached the output limit while writing this call (after {received_chars} \
         characters), so its arguments are incomplete and it was not run."
    );
    if exists {
        msg.push_str(" The file already exists and was left as it was.");
    }
    if matches!(tool_name, "lean_file_replace_str" | "lean_file_replace_lines") {
        msg.push_str(" Make smaller, targeted edits instead of one large replacement.");
    } else if tool_name.starts_with("lean_file_") {
        msg.push_str(&format!(
            " Send less in one call: write a long file in parts under {PART_CHARS} characters, \
             the first with lean_file_write and each next one with lean_file_append."
        ));
    } else {
        msg.push_str(" Send less in one call, or split the work over several calls.");
    }
    msg
}

/// What is appended to a kept call's result.
pub fn kept_note(
    received_chars: usize,
    saved_chars: usize,
    last_line: &str,
    content_closed: bool,
    ends_with_newline: bool,
) -> String {
    let last: String = last_line.chars().take(200).collect();
    if content_closed {
        let trailing = if ends_with_newline {
            " (ends with a newline)"
        } else {
            " (no trailing newline)"
        };
        return format!(
            "[This call was cut off by the output limit after {received_chars} characters, after \
             `content` had already closed. All {saved_chars} characters of `content` were saved, \
             ending with {last:?}{trailing}. Check whether the file is already complete before \
             appending anything more.]"
        );
    }
    format!(
        "[This call was cut off by the output limit after {received_chars} characters, so only \
         its first part arrived. That part was saved: {saved_chars} characters, ending with the \
         line {last:?} (already followed by a newline). Continue with lean_file_append starting \
         directly with the next line — no extra leading newline — in parts under {PART_CHARS} \
         characters.]"
    )
}

/// A call the output limit cut off (its `__error` arguments, and `raw`, what
/// arrived): made into the write or append of what arrived when that can be
/// kept, returning the note for its result, or else given an `__error` that
/// says what happened and what to do. Arguments that are malformed rather
/// than cut off are left as they are.
pub fn resolve(
    tool_name: &str,
    tool_args: &mut Value,
    raw: &str,
    step_hit_limit: bool,
    session_cwd: Option<&str>,
) -> Option<String> {
    let error = tool_args.get("__error").and_then(Value::as_str)?;
    if !looks_cut_off(error, step_hit_limit) {
        return None;
    }
    let received = raw.chars().count();
    let mut exists = false;
    if let Some(kept) = salvage(tool_name, raw) {
        let mut args = kept.args;
        if let Some(cwd) = session_cwd {
            crate::agent::sandbox::qualify_relative_path_args(tool_name, &mut args, cwd);
        }
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        // Resolve relative path against `session_cwd` rather than daemon cwd.
        let check_path = if std::path::Path::new(path).is_absolute() {
            std::path::PathBuf::from(path)
        } else if let Some(cwd) = session_cwd.filter(|c| !c.trim().is_empty()) {
            std::path::Path::new(cwd).join(path)
        } else {
            std::path::PathBuf::from(path)
        };
        // A write would replace an existing file with its first part. A
        // home-relative path cannot be checked here; it is left alone too.
        exists = tool_name == "lean_file_write" && check_path.exists();
        if !exists && !path.starts_with('~') {
            *tool_args = args;
            return Some(kept_note(
                received,
                kept.saved_chars,
                &kept.last_line,
                kept.content_closed,
                kept.ends_with_newline,
            ));
        }
    }
    *tool_args = json!({ "__error": cut_off_message(tool_name, received, exists) });
    None
}

/// A cut-off write or append worth keeping: its arguments with `content`
/// trimmed to its last complete line, and how much that is.
pub struct Kept {
    pub args: Value,
    pub saved_chars: usize,
    pub last_line: String,
    pub content_closed: bool,
    pub ends_with_newline: bool,
}

/// The arguments of a cut-off `tool_name` call, if it is one of the
/// [`SALVAGEABLE_TOOLS`] and what arrived holds a whole `path` and some
/// `content` (the field the cut fell in).
pub fn salvage(tool_name: &str, raw: &str) -> Option<Kept> {
    if !SALVAGEABLE_TOOLS.contains(&tool_name) {
        return None;
    }
    let parsed = parse_prefix(raw)?;
    // Salvage when cut inside `content`, OR when `content` closed and only the
    // trailing brace/whitespace was cut off (do not discard a whole 20k write
    // for a single missing `}`).
    let content_closed = parsed.cut_in.is_none();
    let cut_ok = parsed.cut_in.as_deref() == Some("content") || content_closed;
    if !cut_ok || parsed.trailing_unparsed {
        return None;
    }
    let path = parsed.fields.get("path")?.as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    let content = parsed.fields.get("content")?.as_str()?;
    // If `content` closed completely, keep all of it; otherwise trim to the
    // last complete line so mid-word/leading-`\n` fragments are never saved.
    let kept = if content_closed {
        content.to_string()
    } else {
        match content.rfind('\n') {
            Some(i) if i > 0 => content[..=i].to_string(),
            _ => return None,
        }
    };
    if kept.trim().is_empty() {
        return None;
    }
    let ends_with_newline = kept.ends_with('\n');
    let last_line = kept
        .trim_end_matches(['\r', '\n'])
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();
    let mut args = parsed.fields;
    let saved_chars = kept.chars().count();
    args.insert("content".into(), Value::String(kept));
    Some(Kept {
        args: Value::Object(args),
        saved_chars,
        last_line,
        content_closed,
        ends_with_newline,
    })
}

/// A JSON object read as far as it goes: every field that arrived whole,
/// and the string field the text ended inside, if it ended inside one.
struct Prefix {
    fields: Map<String, Value>,
    cut_in: Option<String>,
    /// True if another field started after `content` and did not finish
    /// (e.g. `"dry_run": tr`), so salvaging might ignore an intended option.
    trailing_unparsed: bool,
}

/// Read `raw`, an object's JSON cut off somewhere, as far as it goes.
fn parse_prefix(raw: &str) -> Option<Prefix> {
    let b = raw.as_bytes();
    let mut i = skip_ws(b, 0);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let mut out = Prefix {
        fields: Map::new(),
        cut_in: None,
        trailing_unparsed: false,
    };
    loop {
        i = skip_ws(b, i);
        match b.get(i) {
            None | Some(b'}') => return Some(out),
            Some(b',') => {
                i += 1;
                continue;
            }
            Some(b'"') => {}
            Some(_) => {
                out.trailing_unparsed = true;
                return Some(out);
            }
        }
        let (key, next, closed) = read_string(raw, i + 1);
        if !closed {
            out.trailing_unparsed = out.fields.contains_key("content");
            return Some(out);
        }
        i = skip_ws(b, next);
        if b.get(i) != Some(&b':') {
            out.trailing_unparsed = out.fields.contains_key("content");
            return Some(out);
        }
        i = skip_ws(b, i + 1);
        match b.get(i) {
            None => {
                out.trailing_unparsed = out.fields.contains_key("content");
                return Some(out);
            }
            Some(b'"') => {
                let (value, next, closed) = read_string(raw, i + 1);
                out.fields.insert(key.clone(), Value::String(value));
                if !closed {
                    out.cut_in = Some(key);
                    return Some(out);
                }
                i = next;
            }
            Some(_) => {
                // Any other value: let serde read exactly one, if it is whole.
                let mut values = serde_json::Deserializer::from_str(&raw[i..]).into_iter::<Value>();
                match values.next() {
                    Some(Ok(v)) => {
                        i += values.byte_offset();
                        // A bare number at the very end may itself be cut.
                        if i >= b.len() && v.is_number() {
                            out.trailing_unparsed = out.fields.contains_key("content");
                            return Some(out);
                        }
                        out.fields.insert(key, v);
                    }
                    _ => return Some(out),
                }
            }
        }
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(|c| c.is_ascii_whitespace()) {
        i += 1;
    }
    i
}

/// A JSON string's text starting just after its opening quote: the decoded
/// text, the index after the closing quote, and whether it was closed. An
/// escape cut in half is dropped.
fn read_string(raw: &str, start: usize) -> (String, usize, bool) {
    let mut out = String::new();
    let mut chars = raw[start..].char_indices().peekable();
    let mut pending_high: Option<u16> = None;
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return (out, start + at + 1, true),
            '\\' => {
                let Some((_, e)) = chars.next() else {
                    break;
                };
                let simple = match e {
                    '"' => Some('"'),
                    '\\' => Some('\\'),
                    '/' => Some('/'),
                    'b' => Some('\u{8}'),
                    'f' => Some('\u{c}'),
                    'n' => Some('\n'),
                    'r' => Some('\r'),
                    't' => Some('\t'),
                    _ => None,
                };
                if let Some(ch) = simple {
                    pending_high = None;
                    out.push(ch);
                    continue;
                }
                if e != 'u' {
                    // Preserve unknown escapes (e.g. `\d`, `\s`, Windows paths)
                    // rather than silently deleting both characters.
                    pending_high = None;
                    out.push('\\');
                    out.push(e);
                    continue;
                }
                let mut hex = String::with_capacity(4);
                let mut hit_delim = false;
                for _ in 0..4 {
                    match chars.peek().copied() {
                        Some((_, '"')) | Some((_, '\\')) => {
                            hit_delim = true;
                            break;
                        }
                        Some((_, h)) => {
                            hex.push(h);
                            chars.next();
                        }
                        None => break,
                    }
                }
                if hex.len() < 4 {
                    if hit_delim {
                        pending_high = None;
                        out.push('\\');
                        out.push('u');
                        out.push_str(&hex);
                        continue;
                    }
                    break;
                }
                let Ok(unit) = u16::from_str_radix(&hex, 16) else {
                    // Non-hex `\u` (e.g. `C:\users\...`): keep verbatim and continue.
                    pending_high = None;
                    out.push('\\');
                    out.push('u');
                    out.push_str(&hex);
                    continue;
                };
                match (pending_high.take(), unit) {
                    (None, 0xD800..=0xDBFF) => pending_high = Some(unit),
                    (Some(_), 0xD800..=0xDBFF) => {
                        out.push('\u{FFFD}');
                        pending_high = Some(unit);
                    }
                    (Some(high), 0xDC00..=0xDFFF) => {
                        if let Some(ch) =
                            char::decode_utf16([high, unit]).next().and_then(Result::ok)
                        {
                            out.push(ch);
                        }
                    }
                    (_, u) => out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}')),
                }
            }
            c => {
                pending_high = None;
                out.push(c);
            }
        }
    }
    (out, raw.len(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(raw: &str) -> Value {
        json!({"__error": "malformed tool arguments: EOF while parsing a string", PARTIAL_KEY: raw})
    }

    #[test]
    fn a_cut_off_call_is_kept_refused_or_explained() {
        let dir = std::env::temp_dir().join(format!("bt-cut-off-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().replace('\\', "/");
        std::fs::write(dir.join("old.md"), "the whole old file").unwrap();

        // A new file: written up to its last whole line, with a note.
        let raw = r#"{"path": "new.md", "content": "line one\nline two\nline thr"#;
        let mut args = cut(raw);
        args.as_object_mut().unwrap().remove(PARTIAL_KEY);
        let note = resolve("lean_file_write", &mut args, raw, true, Some(&cwd)).unwrap();
        assert_eq!(args["path"], format!("{cwd}/new.md"));
        assert_eq!(args["content"], "line one\nline two\n");
        assert!(
            note.contains("\"line two\"") && note.contains("lean_file_append"),
            "{note}"
        );

        // An existing file is never replaced by its first part.
        let raw = r#"{"path": "old.md", "content": "new\ntext\nmo"#;
        let mut args = json!({"__error": "malformed tool arguments: EOF while parsing a string"});
        assert!(resolve("lean_file_write", &mut args, raw, true, Some(&cwd)).is_none());
        let msg = args["__error"].as_str().unwrap();
        assert!(
            msg.contains("output limit") && msg.contains("left as it was"),
            "{msg}"
        );

        // A call whose cut-off arguments mean nothing: explained, not run.
        let raw = r#"{"path": "old.md", "old_str": "the whole", "new_str": "a\nb"#;
        let mut args = json!({"__error": "malformed tool arguments: EOF while parsing a string"});
        assert!(resolve("lean_file_replace_str", &mut args, raw, false, Some(&cwd)).is_none());
        assert!(args["__error"].as_str().unwrap().contains("output limit"));

        // Malformed rather than cut off: left as it was.
        let mut args = json!({"__error": "malformed tool arguments: trailing characters"});
        assert!(resolve("lean_file_write", &mut args, "{} x", false, Some(&cwd)).is_none());
        assert_eq!(
            args["__error"],
            "malformed tool arguments: trailing characters"
        );

        assert_eq!(
            std::fs::read_to_string(dir.join("old.md")).unwrap(),
            "the whole old file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_cut_in_its_content_keeps_the_whole_lines() {
        let raw = r##"{"path": "C:/w/report.md", "content": "# Title\n\nFirst \"para\".\nSecond line, cut sh"##;
        let kept = salvage("lean_file_write", raw).unwrap();
        assert_eq!(kept.args["path"], "C:/w/report.md");
        assert_eq!(kept.args["content"], "# Title\n\nFirst \"para\".\n");
        assert_eq!(kept.last_line, "First \"para\".");
        assert_eq!(kept.saved_chars, 23);
    }

    #[test]
    fn half_an_escape_is_dropped_and_unicode_escapes_decode() {
        let raw = "{\"path\":\"a.md\",\"content\":\"caf\\u00e9 \\ud83d\\ude00\\nnext\\";
        let kept = salvage("lean_file_append", raw).unwrap();
        assert_eq!(kept.args["content"], "café 😀\n");
    }

    #[test]
    fn only_a_cut_in_the_content_of_a_write_is_kept() {
        // Cut in the path: nothing to keep.
        assert!(salvage("lean_file_write", r#"{"path": "C:/w/rep"#).is_none());
        // Content before the path, cut in the path.
        assert!(salvage("lean_file_write", r#"{"content": "x\ny\n", "path": "C:/w"#).is_none());
        // Not a tool whose cut-off content means anything.
        assert!(salvage(
            "lean_file_replace_str",
            r#"{"path":"a","old_str":"x","new_str":"y\nz"#
        )
        .is_none());
        // Nothing but a line in progress.
        assert!(salvage("lean_file_write", r#"{"path":"a.md","content":"   "#).is_none());
    }

    #[test]
    fn other_fields_that_arrived_whole_are_kept() {
        let raw = r#"{"dry_run": false, "path": "a.md", "n": 3, "content": "one\ntw"#;
        let kept = salvage("lean_file_write", raw).unwrap();
        assert_eq!(
            kept.args,
            json!({"dry_run": false, "path": "a.md", "n": 3, "content": "one\n"})
        );
    }

    #[test]
    fn partials_leave_the_saved_call() {
        let mut calls = vec![ToolCall {
            id: "c1".into(),
            r#type: "function".into(),
            function: json!({"name": "lean_file_write", "arguments": {"__error": "malformed", PARTIAL_KEY: "{\"path\""}}),
        }];
        let partials = take_partials(&mut calls);
        assert_eq!(partials["c1"], "{\"path\"");
        assert_eq!(
            calls[0].function["arguments"],
            json!({"__error": "malformed"})
        );
    }

    #[test]
    fn the_message_says_what_happened_and_what_to_do() {
        let m = cut_off_message("lean_file_write", 35_802, true);
        assert!(
            m.contains("output limit")
                && m.contains("left as it was")
                && m.contains("lean_file_append"),
            "{m}"
        );
        let m = cut_off_message("search_web", 900, false);
        assert!(!m.contains("lean_file"), "{m}");
        assert!(looks_cut_off(
            "malformed tool arguments: EOF while parsing a string",
            false
        ));
        assert!(!looks_cut_off(
            "malformed tool arguments: trailing characters",
            false
        ));
    }
}
