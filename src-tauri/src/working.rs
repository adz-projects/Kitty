//! The words of Android's notifications about a chat: the one shown while Kitty
//! works, and the start of the reply shown when it has finished. Pure, and
//! built on every platform so the desktop's tests cover it.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use serde::Serialize;

/// What the Stop button on the notification ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// The turn running in this chat.
    Chat(String),
    /// This cartridge run.
    Run(String),
    /// Waiting for the user to sign in to Google in the browser, which comes
    /// back to an address of this process.
    GoogleSignIn,
}

/// One thing Kitty is busy with.
#[derive(Debug, Clone)]
pub struct Work {
    pub key: String,
    pub stop: Stop,
    /// The chat's name, once it is known and if it has one.
    pub title: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub title: String,
    pub text: String,
    pub stop_label: &'static str,
    /// The chat a tap opens, when there is only one to open.
    pub session_id: Option<String>,
}

/// The notification for `work`, or `None` when there is nothing to show.
pub fn notice(work: &[Work]) -> Option<Notice> {
    match work {
        [] => None,
        [one] => {
            let doing = match one.stop {
                Stop::Chat(_) => "Kitty is working on a reply.",
                Stop::Run(_) => "Kitty is working on a report.",
                Stop::GoogleSignIn => "Kitty is waiting for your Google sign-in.",
            };
            Some(Notice {
                title: one
                    .title
                    .clone()
                    .unwrap_or_else(|| "Kitty is working…".to_string()),
                text: doing.to_string(),
                stop_label: "Stop",
                session_id: match &one.stop {
                    Stop::Chat(id) => Some(id.clone()),
                    Stop::Run(_) | Stop::GoogleSignIn => None,
                },
            })
        }
        many => {
            // A sign-in is no chat; its own title says what it is.
            let chats = many.iter().filter(|w| w.stop != Stop::GoogleSignIn);
            Some(Notice {
                title: match chats.count() {
                    0 | 1 => "Kitty is working…".to_string(),
                    n => format!("Kitty is working in {n} chats"),
                },
                text: many
                    .iter()
                    .filter_map(|w| w.title.as_deref())
                    .collect::<Vec<_>>()
                    .join(", "),
                stop_label: "Stop all",
                session_id: None,
            })
        }
    }
}

/// A chat's own name; `None` for one that hasn't been given any yet.
pub fn chat_name(row: &serde_json::Value) -> Option<String> {
    row.get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty() && *n != "New Chat")
        .map(str::to_string)
}

/// How much of a reply a notification shows (Android unfolds to about this).
const PREVIEW_CHARS: usize = 240;

/// The start of a reply as plain text: no reasoning, code, tables or markdown
/// marks, on one line. Empty when there is nothing readable in it.
pub fn preview(reply: &str) -> String {
    let mut text = String::new();
    let mut in_code = false;
    for line in without_thinking(reply).lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            in_code = !in_code;
            continue;
        }
        if in_code || line.starts_with('|') || line.chars().all(|c| "-*_=".contains(c)) {
            continue;
        }
        let line = plain(line);
        if line.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&line);
        if text.chars().count() > PREVIEW_CHARS {
            break;
        }
    }
    if text.chars().count() <= PREVIEW_CHARS {
        return text;
    }
    let cut: String = text.chars().take(PREVIEW_CHARS).collect();
    // At a word's end, unless that throws much away (a language without
    // spaces, a long address).
    let end = cut
        .rfind(' ')
        .filter(|at| *at > cut.len() / 2)
        .unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end_matches([',', ';', ':', ' ']))
}

/// `reply` without its `<think>` blocks; one left open runs to the end.
fn without_thinking(reply: &str) -> String {
    let mut out = String::new();
    let mut rest = reply;
    while let Some(at) = rest.find("<think>") {
        out.push_str(&rest[..at]);
        rest = match rest[at..].find("</think>") {
            Some(end) => &rest[at + end + "</think>".len()..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// One line without its markdown: heading, quote and list marks, emphasis,
/// code ticks, and links down to their words.
fn plain(line: &str) -> String {
    let line = line.trim_start_matches(['#', '>', ' ']);
    let line = ["- ", "* ", "+ "]
        .iter()
        .find_map(|m| line.strip_prefix(m))
        .unwrap_or(line);
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let link = rest[open..].find("](").and_then(|mid| {
            let end = rest[open + mid..].find(')')?;
            Some((open + mid, open + mid + end + 1))
        });
        let Some((mid, end)) = link else { break };
        out.push_str(rest[..open].trim_end_matches('!'));
        out.push_str(&rest[open + 1..mid]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out.replace("**", "").replace("__", "").replace('`', "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chat(id: &str, title: Option<&str>) -> Work {
        Work {
            key: format!("turn:{id}"),
            stop: Stop::Chat(id.into()),
            title: title.map(Into::into),
        }
    }

    #[test]
    fn the_notice_names_the_one_chat_and_counts_several() {
        assert_eq!(notice(&[]), None);
        let one = notice(&[chat("a", Some("Trip to Oslo"))]).unwrap();
        assert_eq!(one.title, "Trip to Oslo");
        assert_eq!(one.stop_label, "Stop");
        assert_eq!(one.session_id.as_deref(), Some("a"));
        assert_eq!(
            notice(&[chat("a", None)]).unwrap().title,
            "Kitty is working…"
        );
        let two = notice(&[
            chat("a", Some("Trip")),
            chat("b", None),
            chat("c", Some("Tax")),
        ]);
        let two = two.unwrap();
        assert_eq!(two.title, "Kitty is working in 3 chats");
        assert_eq!(two.text, "Trip, Tax");
        assert_eq!(two.stop_label, "Stop all");
        assert_eq!(two.session_id, None);
        let sign_in = Work {
            key: "google-sign-in:1".into(),
            stop: Stop::GoogleSignIn,
            title: Some("Connecting Google".into()),
        };
        let mixed = notice(&[chat("a", Some("Trip")), sign_in]).unwrap();
        assert_eq!(mixed.title, "Kitty is working…");
        assert_eq!(mixed.text, "Trip, Connecting Google");
    }

    #[test]
    fn an_unnamed_chat_has_no_name() {
        assert_eq!(
            chat_name(&json!({ "name": " Tax " })).as_deref(),
            Some("Tax")
        );
        assert_eq!(chat_name(&json!({ "name": "New Chat" })), None);
        assert_eq!(chat_name(&json!({ "name": null })), None);
    }

    #[test]
    fn a_preview_is_the_first_words_without_the_markdown() {
        let reply = "<think>hm, **maybe**</think>\n## Short answer\n\n- Take the **night train** \
                     from [Bergen](https://x.no/a) with `--fast`.\n\n---\n```sh\nrm x\n```\n\
                     | a | b |\n|---|---|\nIt arrives at 7.";
        assert_eq!(
            preview(reply),
            "Short answer Take the night train from Bergen with --fast. It arrives at 7."
        );
        assert_eq!(preview("<think>still going"), "");
        assert_eq!(preview("```\nonly code\n```"), "");
        assert_eq!(preview("see [1] and [2]"), "see [1] and [2]");
    }

    #[test]
    fn a_long_preview_ends_at_a_word_and_never_inside_a_letter() {
        let cut = preview(&"alpha beta ".repeat(60));
        assert!(cut.ends_with("alpha…") || cut.ends_with("beta…"), "{cut}");
        assert!(cut.chars().count() <= PREVIEW_CHARS + 1);
        let cut = preview(&"日本語".repeat(200));
        assert_eq!(cut.chars().count(), PREVIEW_CHARS + 1);
    }
}
