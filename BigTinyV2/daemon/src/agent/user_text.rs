//! Which part of a user message the user wrote.
//!
//! An app may wrap what someone typed in a larger prompt: instructions, a
//! document, search results, then the question. All of it is stored as one
//! user message, because that is what the model was sent. Read back as "what
//! the user said", it is wrong: a summary quoted the document as the user's
//! request, "My name is…" in a quoted letter became a fact about the user, and
//! a word in the instructions looked like a request to recall earlier talk.
//!
//! A session whose metadata has [`META_USER_TEXT_TAG`] names the tag around
//! the typed text (`"user_message"` for `<user_message>…</user_message>`), and
//! the places that read a stored message for the user's words use only that
//! part: compaction and its notes, the `[Original request]` anchor, history
//! recall and titles. The model is still sent the whole message on the turn it
//! belongs to and for as long as it stays in the live tail. Without the key
//! nothing changes.

use serde_json::{json, Value};
use sqlx::SqlitePool;

/// Session metadata: the name of the tag around the user's own words.
pub const META_USER_TEXT_TAG: &str = "user_text_tag";

const MAX_TAG_CHARS: usize = 64;

/// How a message starts that the turn adds for the pictures its tools
/// returned. It has the user's role, and nobody typed it.
pub const TOOL_IMAGES: &str = "Image(s) returned by the tool call(s) above:";

/// Whether a stored message of the user's role is one of those.
pub(crate) fn is_tool_images(content: &str) -> bool {
    content.strip_prefix("[{").is_some_and(|rest| {
        rest.chars()
            .take(200)
            .collect::<String>()
            .contains(TOOL_IMAGES)
    })
}

/// The tag `metadata` names, when it is usable as one.
pub(crate) fn tag_in(metadata: &Value) -> Option<String> {
    let tag = metadata.get(META_USER_TEXT_TAG)?.as_str()?.trim();
    let ok = !tag.is_empty()
        && tag.len() <= MAX_TAG_CHARS
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    ok.then(|| tag.to_string())
}

/// [`tag_in`] on a session's stored metadata.
pub(crate) fn tag_of(metadata: Option<&str>) -> Option<String> {
    tag_in(&serde_json::from_str::<Value>(metadata?).ok()?)
}

/// [`tag_in`] for a session known only by id.
pub(crate) async fn tag_for_session(pool: &SqlitePool, session_id: &str) -> Option<String> {
    let session = crate::storage::sessions::get_session(pool, session_id)
        .await
        .ok()
        .flatten()?;
    tag_of(session.metadata.as_deref())
}

/// The text inside the last `<tag>…</tag>` of `text`, or all of `text` when it
/// has none. The last one, because apps put the typed text after the material:
/// a quoted document that contains the tag cannot stand in for it.
pub(crate) fn own_words<'a>(text: &'a str, tag: &str) -> &'a str {
    let open = format!("<{tag}>");
    let Some(at) = text.rfind(&open) else {
        return text;
    };
    let rest = &text[at + open.len()..];
    rest.rfind(&format!("</{tag}>"))
        .map_or(rest, |end| &rest[..end])
        .trim()
}

/// Cut every user message in `rows` to [`own_words`]. `rows` are the values
/// `compaction::rows_to_values` makes, whose content is text.
pub(crate) fn keep_own_words(rows: &mut [Value], tag: &str) {
    for row in rows {
        if row.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(text) = row.get("content").and_then(Value::as_str) else {
            continue;
        };
        let own = own_words(text, tag);
        if own.len() != text.len() {
            row["content"] = json!(own);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_tagged_block_is_the_users() {
        let prompt = "Rules.\n<note>My name is Ada. <user_message>quoted</user_message></note>\n\
                      <user_message>\nShorten the ending.\n</user_message>";
        assert_eq!(own_words(prompt, "user_message"), "Shorten the ending.");
    }

    #[test]
    fn a_message_without_the_tag_is_all_the_users() {
        assert_eq!(own_words("  Hello there ", "user_message"), "  Hello there ");
        assert_eq!(own_words("<user_message>cut off", "user_message"), "cut off");
    }

    #[test]
    fn an_unusable_tag_is_no_tag() {
        assert_eq!(
            tag_in(&json!({"user_text_tag": "user_message"})).as_deref(),
            Some("user_message")
        );
        for bad in [json!({}), json!({"user_text_tag": ""}), json!({"user_text_tag": "a b"}),
                    json!({"user_text_tag": "<x>"}), json!({"user_text_tag": 3}),
                    json!({"user_text_tag": "x".repeat(65)})] {
            assert_eq!(tag_in(&bad), None, "{bad}");
        }
        assert_eq!(tag_of(None), None);
        assert_eq!(tag_of(Some("not json")), None);
    }

    #[test]
    fn only_user_rows_are_cut() {
        let wrapped = "Rules <user_message>Hi</user_message>";
        let mut rows = vec![
            json!({"role": "user", "content": wrapped}),
            json!({"role": "assistant", "content": wrapped}),
            json!({"role": "user"}),
        ];
        keep_own_words(&mut rows, "user_message");
        assert_eq!(rows[0]["content"], "Hi");
        assert_eq!(rows[1]["content"], wrapped);
        assert!(rows[2].get("content").is_none());
    }
}
